//! Implementation of a host actor for bridiging consensus and the application via a set of channels.

use ractor::{async_trait, Actor, ActorProcessingErr, ActorRef, RpcReplyPort, SpawnErr};
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tracing::{error, warn};

use malachitebft_engine::host::HostMsg;

use crate::app::metrics::Metrics;
use crate::app::types::core::Context;
use crate::msgs::AppMsg;

/// Actor for bridging consensus and the application via a set of channels.
///
/// This actor is responsible for forwarding messages from the
/// consensus actor to the application over a channel, and vice-versa.
pub struct Connector<Ctx>
where
    Ctx: Context,
{
    sender: mpsc::Sender<AppMsg<Ctx>>,

    // TODO: add some metrics
    #[allow(dead_code)]
    metrics: Metrics,
}

impl<Ctx> Connector<Ctx>
where
    Ctx: Context,
{
    pub fn new(sender: mpsc::Sender<AppMsg<Ctx>>, metrics: Metrics) -> Self {
        Connector { sender, metrics }
    }

    pub async fn spawn(
        sender: mpsc::Sender<AppMsg<Ctx>>,
        metrics: Metrics,
    ) -> Result<ActorRef<HostMsg<Ctx>>, SpawnErr>
    where
        Ctx: Context,
    {
        let (actor_ref, _) = Actor::spawn(None, Self::new(sender, metrics), ()).await?;
        Ok(actor_ref)
    }
}

impl<Ctx> Connector<Ctx>
where
    Ctx: Context,
{
    async fn handle_msg(
        &self,
        _myself: ActorRef<HostMsg<Ctx>>,
        msg: HostMsg<Ctx>,
        _state: &mut (),
    ) -> Result<(), ActorProcessingErr> {
        match msg {
            HostMsg::ConsensusReady { reply_to } => {
                let (reply, rx) = oneshot::channel();
                self.sender.send(AppMsg::ConsensusReady { reply }).await?;

                // Do not block processing of other host messages while the app
                // decides on the start height.
                //
                // NOTE: Arc may defer the StartHeight reply to run EL pipeline sync first
                // During this time the sync actor still needs this connector to service
                // GetHistoryMinHeight and tip-value-id queries. Blocking inline
                // here deadlocks that probe against its own reply.
                tokio::spawn(async move {
                    match rx.await {
                        Ok((start_height, updates)) => {
                            if let Err(e) = reply_to.send((start_height, updates)) {
                                error!("ConsensusReady: connector failed to send StartHeight: {e}");
                            }
                        }
                        Err(e) => {
                            // The app dropped the reply without answering;
                            // consensus will not receive its start height.
                            error!("ConsensusReady: app dropped the reply without answering: {e}");
                        }
                    }
                });
            }

            HostMsg::StartedRound {
                height,
                round,
                proposer,
                role,
                reply_to,
            } => {
                let (reply_value, rx) = oneshot::channel();

                self.sender
                    .send(AppMsg::StartedRound {
                        height,
                        round,
                        proposer,
                        role,
                        reply_value,
                    })
                    .await?;

                reply_to.send(rx.await?)?;
            }

            HostMsg::GetValue {
                height,
                round,
                timeout,
                reply_to,
            } => {
                let (reply, rx) = oneshot::channel();

                self.sender
                    .send(AppMsg::GetValue {
                        height,
                        round,
                        timeout,
                        reply,
                    })
                    .await?;

                reply_to.send(rx.await?)?;
            }

            HostMsg::ExtendVote {
                height,
                round,
                value_id,
                vote_extension_policy,
                reply_to,
            } => {
                let (reply, rx) = oneshot::channel();

                self.sender
                    .send(AppMsg::ExtendVote {
                        height,
                        round,
                        value_id,
                        vote_extension_policy,
                        reply,
                    })
                    .await?;

                reply_to.send(rx.await?)?;
            }

            HostMsg::VerifyVoteExtensions {
                height,
                round,
                value_id,
                extensions,
                reply_to,
            } => {
                let (reply, rx) = oneshot::channel();

                self.sender
                    .send(AppMsg::VerifyVoteExtensions {
                        height,
                        round,
                        value_id,
                        extensions,
                        reply,
                    })
                    .await?;

                reply_to.send(rx.await?)?;
            }

            HostMsg::RestreamValue {
                height,
                round,
                valid_round,
                address,
                value_id,
            } => {
                self.sender
                    .send(AppMsg::RestreamProposal {
                        height,
                        round,
                        valid_round,
                        address,
                        value_id,
                    })
                    .await?
            }

            HostMsg::GetHistoryMinHeight { reply_to } => {
                let (reply, rx) = oneshot::channel();

                self.sender
                    .send(AppMsg::GetHistoryMinHeight { reply })
                    .await?;

                // Do not block processing of other messages while the app looks up its history
                forward_reply("GetHistoryMinHeight", rx, reply_to);
            }

            HostMsg::ReceivedProposalPart {
                from,
                published_by,
                part,
                reply_to,
            } => {
                let (reply, rx) = oneshot::channel();

                self.sender
                    .send(AppMsg::ReceivedProposalPart {
                        from,
                        published_by,
                        part,
                        reply,
                    })
                    .await?;

                if let Some(value) = rx.await? {
                    reply_to.send(value)?;
                }
            }

            HostMsg::Decided {
                certificate,
                extensions,
                reply_to,
            } => {
                let (reply, rx) = oneshot::channel();

                self.sender
                    .send(AppMsg::Decided {
                        certificate,
                        extensions,
                        reply,
                    })
                    .await?;

                // Do not block processing of other messages while the app commits the decision
                tokio::spawn(async move {
                    if let Ok(()) = rx.await {
                        if let Err(e) = reply_to.send(()) {
                            error!("Decided: connector failed to send ack: {e}");
                        }
                    }
                });
            }

            HostMsg::Finalized {
                certificate,
                extensions,
                evidence,
                reply_to,
            } => {
                let (reply, rx) = oneshot::channel();

                self.sender
                    .send(AppMsg::Finalized {
                        certificate,
                        extensions,
                        evidence,
                        reply,
                    })
                    .await?;

                // Do not block processing of other messages while waiting for the next height
                tokio::spawn(async move {
                    if let Ok(params) = rx.await {
                        if let Err(e) = reply_to.send(params) {
                            error!("Finalized: connector failed to send StartHeight: {e}");
                        }
                    }
                });
            }

            HostMsg::GetDecidedValues { range, reply_to } => {
                let (reply, rx) = oneshot::channel();

                self.sender
                    .send(AppMsg::GetDecidedValues { range, reply })
                    .await?;

                // Do not block processing of other messages while the app reads the decided values
                forward_reply("GetDecidedValues", rx, reply_to);
            }

            HostMsg::ProcessSyncedValue {
                height,
                round,
                proposer,
                value_bytes,
                certificate_value_id,
                reply_to,
            } => {
                let (reply, rx) = oneshot::channel();

                self.sender
                    .send(AppMsg::ProcessSyncedValue {
                        height,
                        round,
                        proposer,
                        value_bytes,
                        certificate_value_id,
                        reply,
                    })
                    .await?;

                reply_to.send(rx.await?)?;
            }
        };

        Ok(())
    }
}

/// Waits for the app's answer in a spawned task and sends it to the caller.
///
/// If the caller set a timeout, stops waiting when it expires. The app's reply
/// is then closed, so the app can see that nobody waits for its answer.
fn forward_reply<T>(name: &'static str, rx: oneshot::Receiver<T>, reply_to: RpcReplyPort<T>)
where
    T: Send + 'static,
{
    tokio::spawn(async move {
        let result = match reply_to.get_timeout() {
            // The caller started its timer before this one, so the caller
            // has already stopped waiting when this timer expires.
            Some(timeout) => match tokio::time::timeout(timeout, rx).await {
                Ok(result) => result,
                Err(_) => {
                    warn!("{name}: caller stopped waiting for the reply");
                    return;
                }
            },
            None => rx.await,
        };

        match result {
            Ok(value) => {
                if reply_to.send(value).is_err() {
                    // The caller stopped waiting, e.g. after a timeout.
                    warn!("{name}: caller stopped waiting for the reply");
                }
            }
            Err(e) => {
                error!("{name}: app dropped the reply without answering: {e}");
            }
        }
    });
}

#[async_trait]
impl<Ctx> Actor for Connector<Ctx>
where
    Ctx: Context,
{
    type Msg = HostMsg<Ctx>;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        _args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if let Err(e) = self.handle_msg(myself, msg, state).await {
            tracing::error!("Error processing message: {e}");
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use malachitebft_test::{Address, Height, TestContext};
    use tokio::time::timeout;

    use super::*;
    use crate::app::consensus::Role;
    use crate::app::types::core::Round;
    use crate::app::types::sync::RawDecidedValue;
    use crate::app::types::ProposedValue;
    use crate::Reply;

    type Ctx = TestContext;

    const WAIT: Duration = Duration::from_secs(2);

    async fn spawn_connector() -> (ActorRef<HostMsg<Ctx>>, mpsc::Receiver<AppMsg<Ctx>>) {
        let (tx, rx) = mpsc::channel(16);
        let connector = Connector::spawn(tx, Metrics::new()).await.unwrap();
        (connector, rx)
    }

    async fn next_app_msg(app: &mut mpsc::Receiver<AppMsg<Ctx>>) -> AppMsg<Ctx> {
        timeout(WAIT, app.recv())
            .await
            .expect("app did not receive the next message in time")
            .expect("app channel closed")
    }

    async fn await_reply<T>(rx: oneshot::Receiver<T>) -> Result<T, oneshot::error::RecvError> {
        timeout(WAIT, rx)
            .await
            .expect("caller did not receive a reply in time")
    }

    fn get_decided_values(
        connector: &ActorRef<HostMsg<Ctx>>,
    ) -> oneshot::Receiver<Vec<RawDecidedValue<Ctx>>> {
        let (reply_to, rx) = oneshot::channel();
        send_get_decided_values(connector, reply_to.into());
        rx
    }

    /// Sends the request like a caller that waits at most `caller_timeout`.
    fn get_decided_values_with_timeout(
        connector: &ActorRef<HostMsg<Ctx>>,
        caller_timeout: Duration,
    ) -> oneshot::Receiver<Vec<RawDecidedValue<Ctx>>> {
        let (reply_to, rx) = oneshot::channel();
        send_get_decided_values(connector, (reply_to, caller_timeout).into());
        rx
    }

    fn send_get_decided_values(
        connector: &ActorRef<HostMsg<Ctx>>,
        reply_to: RpcReplyPort<Vec<RawDecidedValue<Ctx>>>,
    ) {
        connector
            .cast(HostMsg::GetDecidedValues {
                range: Height::new(1)..=Height::new(1),
                reply_to,
            })
            .unwrap();
    }

    fn get_history_min_height(connector: &ActorRef<HostMsg<Ctx>>) -> oneshot::Receiver<Height> {
        let (reply_to, rx) = oneshot::channel();
        connector
            .cast(HostMsg::GetHistoryMinHeight {
                reply_to: reply_to.into(),
            })
            .unwrap();
        rx
    }

    fn started_round(
        connector: &ActorRef<HostMsg<Ctx>>,
    ) -> oneshot::Receiver<Vec<ProposedValue<Ctx>>> {
        let (reply_to, rx) = oneshot::channel();
        connector
            .cast(HostMsg::StartedRound {
                height: Height::new(1),
                round: Round::new(0),
                proposer: Address::new([0; 20]),
                role: Role::Validator,
                reply_to: reply_to.into(),
            })
            .unwrap();
        rx
    }

    async fn expect_get_decided_values(
        app: &mut mpsc::Receiver<AppMsg<Ctx>>,
    ) -> Reply<Vec<RawDecidedValue<Ctx>>> {
        match next_app_msg(app).await {
            AppMsg::GetDecidedValues { reply, .. } => reply,
            _ => panic!("expected AppMsg::GetDecidedValues"),
        }
    }

    async fn expect_get_history_min_height(app: &mut mpsc::Receiver<AppMsg<Ctx>>) -> Reply<Height> {
        match next_app_msg(app).await {
            AppMsg::GetHistoryMinHeight { reply } => reply,
            _ => panic!("expected AppMsg::GetHistoryMinHeight"),
        }
    }

    /// Checks that the connector forwards a new request to the app and
    /// delivers the app's reply to the caller.
    async fn assert_serves_get_history_min_height(
        connector: &ActorRef<HostMsg<Ctx>>,
        app: &mut mpsc::Receiver<AppMsg<Ctx>>,
    ) {
        let rx = get_history_min_height(connector);
        expect_get_history_min_height(app)
            .await
            .send(Height::new(7))
            .unwrap();
        assert_eq!(await_reply(rx).await.unwrap(), Height::new(7));
    }

    #[tokio::test]
    async fn get_decided_values_does_not_block_other_host_messages() {
        let (connector, mut app) = spawn_connector().await;

        // The app receives the request but does not answer yet.
        let decided_rx = get_decided_values(&connector);
        let decided_reply = expect_get_decided_values(&mut app).await;

        // Consensus still gets its reply in the meantime.
        let started_rx = started_round(&connector);
        match next_app_msg(&mut app).await {
            AppMsg::StartedRound { reply_value, .. } => reply_value.send(Vec::new()).unwrap(),
            _ => panic!("expected AppMsg::StartedRound"),
        }
        assert!(await_reply(started_rx).await.unwrap().is_empty());

        assert_serves_get_history_min_height(&connector, &mut app).await;

        // The pending request is answered once the app replies.
        decided_reply.send(Vec::new()).unwrap();
        assert!(await_reply(decided_rx).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn get_history_min_height_does_not_block_other_host_messages() {
        let (connector, mut app) = spawn_connector().await;

        // The app receives the request but does not answer yet.
        let min_height_rx = get_history_min_height(&connector);
        let min_height_reply = expect_get_history_min_height(&mut app).await;

        let decided_rx = get_decided_values(&connector);
        expect_get_decided_values(&mut app)
            .await
            .send(Vec::new())
            .unwrap();
        assert!(await_reply(decided_rx).await.unwrap().is_empty());

        // The pending request is answered once the app replies.
        min_height_reply.send(Height::new(3)).unwrap();
        assert_eq!(await_reply(min_height_rx).await.unwrap(), Height::new(3));
    }

    #[tokio::test]
    async fn get_decided_values_reply_after_caller_gave_up_does_not_block_connector() {
        let (connector, mut app) = spawn_connector().await;

        let decided_rx = get_decided_values(&connector);
        let decided_reply = expect_get_decided_values(&mut app).await;

        // The caller stops waiting before the app answers.
        drop(decided_rx);

        // The connector serves other requests while the app's reply is pending.
        assert_serves_get_history_min_height(&connector, &mut app).await;

        // The late reply does not block the connector either.
        decided_reply.send(Vec::new()).unwrap();
        assert_serves_get_history_min_height(&connector, &mut app).await;
    }

    #[tokio::test]
    async fn app_dropping_get_decided_values_reply_does_not_block_connector() {
        let (connector, mut app) = spawn_connector().await;

        let decided_rx = get_decided_values(&connector);
        let decided_reply = expect_get_decided_values(&mut app).await;

        // The connector serves other requests while the app's reply is pending.
        assert_serves_get_history_min_height(&connector, &mut app).await;

        drop(decided_reply);

        // The caller sees the request fail instead of waiting forever.
        assert!(await_reply(decided_rx).await.is_err());

        assert_serves_get_history_min_height(&connector, &mut app).await;
    }

    #[tokio::test]
    async fn app_reply_closes_when_caller_timeout_expires() {
        let (connector, mut app) = spawn_connector().await;

        let decided_rx = get_decided_values_with_timeout(&connector, Duration::from_millis(100));
        let mut decided_reply = expect_get_decided_values(&mut app).await;

        // The app can see that nobody waits for its answer any more.
        timeout(WAIT, decided_reply.closed())
            .await
            .expect("app reply was not closed after the caller timeout");
        assert!(decided_reply.send(Vec::new()).is_err());

        assert!(await_reply(decided_rx).await.is_err());
        assert_serves_get_history_min_height(&connector, &mut app).await;
    }

    #[tokio::test]
    async fn reply_before_caller_timeout_reaches_caller() {
        let (connector, mut app) = spawn_connector().await;

        let decided_rx = get_decided_values_with_timeout(&connector, Duration::from_secs(60));
        let decided_reply = expect_get_decided_values(&mut app).await;

        // The connector serves other requests while the app's reply is pending.
        assert_serves_get_history_min_height(&connector, &mut app).await;

        decided_reply.send(Vec::new()).unwrap();
        assert!(await_reply(decided_rx).await.unwrap().is_empty());
    }
}
