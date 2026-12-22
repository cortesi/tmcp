//! Explicit input-required results of a handler whose client tmcp can ask
//! directly: a legacy client, or a client in the same process.

use futures::future::try_join_all;
use serde_json::Value;

use super::dispatch::check_input_requests;
use crate::{
    Error, Result, ServerCtx, ServerHandler,
    schema::{ClientRequest, InputRequest, InputResponses},
};

/// The most rounds of client input that one request runs.
const MAX_INPUT_ROUNDS: usize = 32;

/// Run a request whose handler may ask for input with explicit input-required
/// results.
///
/// Each round asks the client for every input at the same time, and runs the
/// handler again with the answers and its state.
pub async fn run<H: ServerHandler + ?Sized>(
    handler: &H,
    ctx: &ServerCtx,
    request: ClientRequest,
) -> Result<Value> {
    let mut round = ctx.clone();
    let mut rounds = 0;
    loop {
        let input = match handler.handle_request(&round, request.clone()).await {
            Err(Error::InputRequired(input)) => *input,
            outcome => return outcome,
        };
        if rounds == MAX_INPUT_ROUNDS {
            return Err(Error::InternalError(format!(
                "the handler asked for client input more than {MAX_INPUT_ROUNDS} times"
            )));
        }
        rounds += 1;
        check_input_requests(&input)?;
        let asks = input.input_requests.iter().map(|(key, ask)| async move {
            let answer = match ask {
                InputRequest::Elicit(params) => {
                    serde_json::to_value(ctx.elicit((**params).clone()).await?)
                }
                InputRequest::CreateMessage(params) => {
                    serde_json::to_value(ctx.create_message((**params).clone()).await?)
                }
                InputRequest::ListRoots(_) => serde_json::to_value(ctx.list_roots().await?),
            }?;
            Ok::<_, Error>((key.clone(), answer))
        });
        let answers = try_join_all(asks).await?;
        round = ctx.with_input(
            InputResponses(answers.into_iter().collect()),
            input.request_state,
        );
    }
}
