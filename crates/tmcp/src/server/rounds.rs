//! Explicit input-required results of a handler whose client tmcp can ask
//! directly: a legacy client, or a client in the same process.

use futures::future::try_join_all;
use serde_json::Value;
use tokio::{select, time::sleep};

use super::{dispatch::check_input_requests, held::DEFAULT_LIFETIME};
use crate::{
    Error, Result, ServerCtx, ServerHandler,
    request_handler::state_retry_pause,
    schema::{ClientRequest, InputRequest, InputResponses, ServerRequest},
};

/// The most rounds of client input that one request runs.
const MAX_INPUT_ROUNDS: usize = 32;

/// Run a request whose handler may ask for input with explicit input-required
/// results.
///
/// Each round asks the client for every input at the same time, and runs the
/// handler again with the answers and its state. A round without input waits
/// before the next one, and the cancellation of the request ends the run there.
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
        if input.input_requests.is_empty() {
            select! {
                biased;
                () = ctx.cancelled() => return Err(ctx.cancelled_error()),
                () = sleep(state_retry_pause(rounds)) => {}
            }
        }
        let asks = input.input_requests.iter().map(|(key, ask)| async move {
            let request = match ask {
                InputRequest::Elicit(params) => ServerRequest::Elicit(params.clone()),
                InputRequest::CreateMessage(params) => ServerRequest::CreateMessage(params.clone()),
                InputRequest::ListRoots(_) => ServerRequest::list_roots(),
            };
            // The client has the time that a modern client has for a retry.
            let answer = ctx.request_with_timeout::<Value>(request, Some(DEFAULT_LIFETIME));
            Ok::<_, Error>((key.clone(), answer.await?))
        });
        let answers = try_join_all(asks).await?;
        round = ctx.with_input(
            InputResponses(answers.into_iter().collect()),
            input.request_state,
        );
    }
}
