//! Client input: the client handler answers what a server asks for.

use futures::future::try_join_all;

use super::Client;
use crate::{
    Error, Result,
    connection::ClientHandler,
    schema::{InputRequest, InputRequests, InputResponses},
};

impl<C: ClientHandler + 'static> Client<C> {
    /// Answer input requests with the client handler, all at the same time.
    ///
    /// The handler sees none of them when one needs a capability that this
    /// client did not declare.
    pub(super) async fn answer_requests(&self, requests: &InputRequests) -> Result<InputResponses> {
        let context = &self
            .connection
            .as_ref()
            .ok_or(Error::ConnectionClosed)?
            .context;
        for ask in requests.0.values() {
            if let Some(missing) = self.capabilities.missing(&ask.required_capabilities()) {
                return Err(Error::MissingClientCapability(Box::new(missing)));
            }
        }
        let answers = requests.iter().map(|(key, ask)| async move {
            let answer = match ask {
                InputRequest::Elicit(params) => {
                    serde_json::to_value(self.handler.elicit(context, (**params).clone()).await?)
                }
                InputRequest::CreateMessage(params) => serde_json::to_value(
                    self.handler
                        .create_message(context, (**params).clone())
                        .await?,
                ),
                InputRequest::ListRoots(_) => {
                    serde_json::to_value(self.handler.list_roots(context).await?)
                }
            }?;
            Ok::<_, Error>((key.clone(), answer))
        });
        let answers = try_join_all(answers).await?;
        Ok(InputResponses(answers.into_iter().collect()))
    }
}
