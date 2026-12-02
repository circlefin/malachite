use std::time::Duration;

use bytes::Bytes;
use eyre::eyre;
use tokio::time::sleep;
use tracing::{debug, error, info};

use malachitebft_app_channel::app::engine::host::{HeightParams, SyncedValueOutcome};
use malachitebft_app_channel::app::streaming::StreamContent;
use malachitebft_app_channel::app::types::core::utils::height::HeightRangeExt;
use malachitebft_app_channel::app::types::core::{
    ExtendedCommitCertificate, Round, Validity, VoteExtensionPolicy,
};
use malachitebft_app_channel::app::types::sync::RawDecidedValue;
use malachitebft_app_channel::app::types::ProposedValue;
use malachitebft_app_channel::{AppMsg, Channels, NetworkMsg};
use malachitebft_test::{Height, TestContext};

use crate::state::{decode_value, encode_value, State};

/// Periodically request a state dump from consensus and print it to the console
fn monitor_state(
    tx_request: tokio::sync::mpsc::Sender<malachitebft_app_channel::ConsensusRequest<TestContext>>,
) {
    use malachitebft_app_channel::{ConsensusRequest, ConsensusRequestError};

    tokio::spawn(async move {
        loop {
            match ConsensusRequest::dump_state(&tx_request).await {
                Ok(dump) => {
                    tracing::debug!("State dump: {dump:#?}");
                }
                Err(ConsensusRequestError::Recv) => {
                    tracing::error!("Failed to receive state dump from consensus");
                }
                Err(ConsensusRequestError::Full) => {
                    tracing::error!("Consensus request channel full");
                }
                Err(ConsensusRequestError::Closed) => {
                    tracing::error!("Consensus request channel closed");
                    break;
                }
            }

            sleep(Duration::from_secs(1)).await;
        }
    });
}

/// Reload the tracing subscriber log level based on the current round.
/// Increases log level to Debug when round > 0, resets when back to round 0.
fn reload_log_level(_height: Height, round: Round) {
    use malachitebft_test_cli::logging;

    if round.as_i64() > 0 {
        logging::reload(logging::LogLevel::Debug);
    } else {
        logging::reset();
    }
}

fn height_params(state: &State, height: Height) -> HeightParams<TestContext> {
    let vote_extension_policy = if state.config.test.vote_extensions.enabled {
        VoteExtensionPolicy::Required
    } else {
        VoteExtensionPolicy::Disabled
    };

    HeightParams::new(
        state.get_validator_set(height),
        state.get_timeouts(height),
        state.config.test.target_time,
    )
    .with_vote_extension_policy(vote_extension_policy)
}

pub async fn run(state: &mut State, channels: &mut Channels<TestContext>) -> eyre::Result<()> {
    // If the MALACHITE_MONITOR_STATE env var is set, start monitoring the consensus state
    if std::env::var("MALACHITE_MONITOR_STATE").is_ok() {
        monitor_state(channels.requests.clone());
    }

    while let Some(msg) = channels.consensus.recv().await {
        match msg {
            // The first message to handle is the `ConsensusReady` message, signaling to the app
            // that Malachite is ready to start consensus
            AppMsg::ConsensusReady { reply } => {
                let start_height = state
                    .store
                    .max_decided_value_height()
                    .await
                    .map(|height| height.increment())
                    .unwrap_or_else(|| Height::new(1));

                info!(%start_height, "Consensus is ready");

                sleep(Duration::from_millis(200)).await;

                // We can simply respond by telling the engine to start consensus
                // at the next height, and provide it with the appropriate validator set
                let params = height_params(state, start_height);

                if reply.send((start_height, params)).is_err() {
                    error!("Failed to send ConsensusReady reply");
                }
            }

            // The next message to handle is the `StartRound` message, signaling to the app
            // that consensus has entered a new round (including the initial round 0)
            AppMsg::StartedRound {
                height,
                round,
                proposer,
                role,
                reply_value,
            } => {
                info!(%height, %round, %proposer, ?role, "Started round");

                // Consensus publishes the round's snapshot before it sends `StartedRound`, so it
                // covers this height, unless consensus is not running yet and admits every value.
                let published = channels.value_admission.snapshot().height();
                assert!(
                    published.is_none() || published == Some(height),
                    "published value admission covers {published:?}, round started at {height}"
                );

                reload_log_level(height, round);

                // We can use that opportunity to update our internal state
                state.current_height = height;
                state.current_round = round;
                state.current_proposer = Some(proposer);

                let pending_parts = state
                    .store
                    .get_pending_proposal_parts(height, round)
                    .await?;

                info!(%height, %round, "Found {} pending proposal parts, validating...", pending_parts.len());

                for parts in &pending_parts {
                    // Remove the parts from pending
                    state
                        .store
                        .remove_pending_proposal_parts(parts.clone())
                        .await?;

                    match state.validate_proposal_parts(parts) {
                        Ok(()) => {
                            // Validation passed - convert to ProposedValue and move to undecided.
                            // Also cache the original parts keyed by value_id so a later
                            // RestreamProposal can replay them verbatim.
                            let parts_for_store = parts.clone();
                            let mut value = State::assemble_value_from_parts(parts.clone())?;

                            // Use middleware to determine validity
                            if let Some(middleware) = &state.middleware {
                                value.validity = middleware.get_validity(
                                    &state.ctx,
                                    value.height,
                                    value.round,
                                    &value.value,
                                );
                            }

                            let validity = value.validity;
                            let value_id = value.value.id();
                            state.store.store_undecided_proposal(value).await?;
                            state
                                .store
                                .store_undecided_proposal_parts(
                                    parts_for_store.height,
                                    value_id,
                                    parts_for_store,
                                )
                                .await?;
                            info!(
                                height = %parts.height,
                                round = %parts.round,
                                proposer = %parts.proposer,
                                validity = ?validity,
                                "Moved valid pending proposal to undecided after validation"
                            );
                        }
                        Err(error) => {
                            // Validation failed, log error
                            error!(
                                height = %parts.height,
                                round = %parts.round,
                                proposer = %parts.proposer,
                                error = ?error,
                                "Removed invalid pending proposal"
                            );
                        }
                    }
                }

                // If we have already built or seen values for this height and round,
                // send them back to consensus. This may happen when we are restarting after a crash.
                let proposals = state.store.get_undecided_proposals(height, round).await?;
                info!(%height, %round, "Found {} undecided proposals", proposals.len());

                if reply_value.send(proposals).is_err() {
                    error!("Failed to send undecided proposals");
                }
            }

            // At some point, we may end up being the proposer for that round, and the engine
            // will then ask us for a value to propose to the other validators.
            AppMsg::GetValue {
                height,
                round,
                timeout: _,
                reply,
            } => {
                // NOTE: We can ignore the timeout as we are building the value right away.
                // If we were let's say reaping as many txes from a mempool and executing them,
                // then we would need to respect the timeout and stop at a certain point.

                info!(%height, %round, "Consensus is requesting a value to propose");
                tracing::debug!(%height, %round, "Middleware: {:?}", state.ctx.middleware());

                // Here it is important that, if we have previously built a value for this height and round,
                // we send back the very same value.
                let proposal = match state.get_previously_built_value(height, round).await? {
                    Some(mut proposal) => {
                        state
                            .ctx
                            .middleware()
                            .on_propose_value(&state.ctx, &mut proposal, true);

                        proposal
                    }
                    None => {
                        // If we have not previously built a value for that very same height and round,
                        // we need to create a new value to propose and send it back to consensus.
                        let mut proposal = state.propose_value(height, round).await?;

                        state
                            .ctx
                            .middleware()
                            .on_propose_value(&state.ctx, &mut proposal, false);

                        proposal
                    }
                };

                // Send it to consensus
                if reply.send(proposal.clone()).is_err() {
                    error!("Failed to send GetValue reply");
                }

                // The POL round is always nil when we propose a newly built value.
                // See L15/L18 of the Tendermint algorithm.
                let pol_round = Round::Nil;

                // Break the value into parts and publish them. Also cache the
                // canonical `ProposalParts` keyed by `(height, value_id)` so
                // that we (and restream callers) can replay the exact parts
                // later without re-signing.
                let value_id = proposal.value.id();
                let (proposal_parts, stream_msgs) = state.stream_proposal(proposal, pol_round);
                state
                    .store
                    .store_undecided_proposal_parts(height, value_id, proposal_parts)
                    .await?;

                for stream_message in stream_msgs {
                    debug!(%height, %round, "Streaming proposal part: {stream_message:?}");

                    channels
                        .network
                        .send(NetworkMsg::PublishProposalPart(stream_message))
                        .await?;
                }
            }

            // On the receiving end of these proposal parts (ie. when we are not the proposer),
            // we need to process these parts and re-assemble the full value.
            // To this end, we store each part that we receive and assemble the full value once we
            // have all its constituent parts. Then we send that value back to consensus for it to
            // consider and vote for or against it (ie. vote `nil`), depending on its validity.
            AppMsg::ReceivedProposalPart {
                from,
                published_by,
                part,
                reply,
            } => {
                let part_type = match &part.content {
                    StreamContent::Data(part) => part.get_type(),
                    StreamContent::Fin => "end of stream",
                };

                debug!(%from, %part.sequence, part.type = %part_type, "Received proposal part");

                let proposed_value = state
                    .received_proposal_part(from, published_by, part)
                    .await?;

                if reply.send(proposed_value).is_err() {
                    error!("Failed to send ReceivedProposalPart reply");
                }
            }

            // After some time, consensus will finally reach a decision on the value
            // to commit for the current height, and will notify the application,
            // providing it with a commit certificate which contains the ID of the value
            // that was decided on as well as the set of commits for that value,
            // ie. the precommits together with their (aggregated) signatures.
            AppMsg::Decided {
                certificate,
                extensions,
                reply,
            } => {
                assert!(!certificate.commit_signatures.is_empty());

                info!(
                    height = %certificate.height,
                    round = %certificate.round,
                    value = %certificate.value_id,
                    signatures = certificate.commit_signatures.len(),
                    "Consensus has decided on value, awaiting Finalized message..."
                );

                let skip = state
                    .middleware
                    .as_ref()
                    .is_some_and(|m| m.skip_early_commit(&state.ctx, &certificate));

                if skip {
                    info!(
                        height = %certificate.height,
                        "Middleware: skipping early decision commit"
                    );
                } else {
                    // Commit the decision now so Sync can see it (with extensions).
                    let certificate =
                        ExtendedCommitCertificate::from_commit_certificate_and_extensions(
                            certificate,
                            extensions,
                        );
                    if let Err(e) = state.store_decided(certificate).await {
                        error!("Failed to store decided value: {e}");
                    }
                }

                if reply.send(()).is_err() {
                    error!("Failed to send Decided reply");
                }
            }

            AppMsg::Finalized {
                certificate,
                extensions,
                evidence: _,
                reply,
            } => {
                info!(
                    height = %certificate.height,
                    round = %certificate.round,
                    value = %certificate.value_id,
                    signatures = certificate.commit_signatures.len(),
                    "Consensus has finalized height, finalizing..."
                );
                assert!(!certificate.commit_signatures.is_empty());

                // When that happens, we store the decided value in our store
                let certificate = ExtendedCommitCertificate::from_commit_certificate_and_extensions(
                    certificate,
                    extensions,
                );
                if let Err(e) = state.finalize(certificate).await {
                    error!("Finalize failed at height {}: {e}", state.current_height);
                    return Err(e);
                }

                // And then we instruct consensus to start the next height
                // NOTE: `current_height` has already been incremented in `finalize()`
                let params = height_params(state, state.current_height);

                if reply.send(params).is_err() {
                    error!("Failed to send StartHeight reply");
                }

                if state.config.test.target_time.is_none() {
                    sleep(Duration::from_millis(500)).await;
                }
            }

            // It may happen that our node is lagging behind its peers. In that case,
            // a synchronization mechanism will automatically kick to try and catch up to
            // our peers. When that happens, some of these peers will send us decided values
            // for the current height only (not for future heights). When the engine receives
            // such a value, it will forward to the application to decode it from its wire format
            // and send back the decoded value to consensus.
            AppMsg::ProcessSyncedValue {
                height,
                round,
                proposer,
                value_bytes,
                certificate_value_id,
                reply,
            } => {
                info!(%height, %round, "Processing synced value");

                let middleware = state.middleware.as_ref();
                let fail_processing = middleware
                    .is_some_and(|m| m.fail_synced_value_processing(&state.ctx, height, round));
                let fail_decode = middleware
                    .is_some_and(|m| m.fail_synced_value_decode(&state.ctx, height, round));
                let value_bytes = middleware
                    .and_then(|m| m.replace_synced_value_bytes(&state.ctx, height, round))
                    .unwrap_or(value_bytes);

                let outcome = if fail_processing {
                    // Simulate a local/transient processing failure (e.g. the
                    // execution layer being temporarily unavailable). The peer
                    // is not at fault, so report a `LocalTransientError` — the
                    // sync layer re-requests without penalizing or excluding it.
                    error!(%height, %round, "Transient failure while processing synced value");
                    SyncedValueOutcome::LocalTransientError
                } else {
                    // A forced (`fail_decode`) or genuine decode failure yields
                    // no value: undecodable bytes are a peer-attributable fault.
                    let decoded = if fail_decode {
                        None
                    } else {
                        decode_value(value_bytes)
                    };

                    if let Some(value) = decoded {
                        let value_id = value.id();

                        if value_id == certificate_value_id {
                            let proposal = ProposedValue {
                                height,
                                round,
                                valid_round: Round::Nil,
                                proposer,
                                value,
                                validity: Validity::Valid,
                            };

                            let reply_round = middleware.map_or(round, |m| {
                                m.synced_value_reply_round(&state.ctx, height, round)
                            });

                            // TODO: We plan to add some validation here in the future.
                            state.store_synced_value(proposal.clone()).await?;

                            SyncedValueOutcome::Verdict(ProposedValue {
                                round: reply_round,
                                ..proposal
                            })
                        } else {
                            // The bytes decode to a value the certificate does not
                            // cover, so the peer that served them is at fault.
                            error!(
                                %height, %round, %value_id, %certificate_value_id,
                                "Synced value is not the value covered by the commit certificate"
                            );

                            if let Some(middleware) = middleware {
                                middleware.on_synced_value_id_mismatch(&state.ctx, height, round);
                            }

                            SyncedValueOutcome::PeerFault
                        }
                    } else {
                        error!(%height, %round, "Failed to decode synced value");
                        SyncedValueOutcome::PeerFault
                    }
                };

                if reply.send(outcome).is_err() {
                    error!("Failed to send ProcessSyncedValue reply");
                }
            }

            // If, on the other hand, we are not lagging behind but are instead asked by one of
            // our peer to help them catch up because they are the one lagging behind,
            // then the engine might ask the application to provide with the value
            // that was decided at some lower height. In that case, we fetch it from our store
            // and send it to consensus.
            AppMsg::GetDecidedValues { range, reply } => {
                info!(?range, "Received sync request for decided values");

                let mut values = Vec::new();

                for height in range.iter_heights() {
                    if let Some(decided_value) = state.get_decided_value(height).await {
                        let raw_decided_value = RawDecidedValue {
                            certificate: decided_value.certificate,
                            value_bytes: encode_value(&decided_value.value),
                        };
                        values.push(raw_decided_value);
                    }
                }

                if reply.send(values).is_err() {
                    error!("Failed to send GetDecidedValues reply");
                }
            }

            // In order to figure out if we can help a peer that is lagging behind,
            // the engine may ask us for the height of the earliest available value in our store.
            AppMsg::GetHistoryMinHeight { reply } => {
                let min_height = state.get_earliest_height().await;

                if reply.send(min_height).is_err() {
                    error!("Failed to send GetHistoryMinHeight reply");
                }
            }

            AppMsg::RestreamProposal {
                height,
                round,
                valid_round,
                address,
                value_id,
            } => {
                // Load the original, validated `ProposalParts` we cached when we first saw this
                // value (keyed by `(height, value_id)`, across all rounds). Replaying them preserves
                // the original `Init.height`/`Init.round`/proposer and the `Fin` signature, so peers
                // can validate and store the restream just like the first emission.
                //
                // The cached parts may originate from a different round and a different proposer
                // than the ones in the restream request: the cache is keyed by `(height, value_id)`
                // across rounds, so when the same value is re-proposed in a later round (e.g. via
                // `valid_value`/ `pol_round`) by a different leader, the request's `round` and `address`
                // reflect the round being restreamed, while the cached `parts.round` and `parts.proposer`
                // reflect the round in which we first received the parts. We intentionally replay
                // the original signed parts unchanged as rebuilding and re-signing as `address` would
                // forge a signature we do not hold.
                let Some(parts) = state
                    .store
                    .get_undecided_proposal_parts(height, value_id)
                    .await?
                else {
                    info!(
                        %height,
                        %round,
                        %valid_round,
                        %value_id,
                        "No cached proposal parts for restream; skipping"
                    );
                    continue;
                };

                info!(
                    %height,
                    requested_round = %round,
                    requested_valid_round = %valid_round,
                    requested_proposer = %address,
                    cached_round = %parts.round,
                    cached_proposer = %parts.proposer,
                    %value_id,
                    "Restreaming existing proposal: replaying original parts from \
                     cached_round/cached_proposer for restream at \
                     requested_round/requested_valid_round/requested_proposer"
                );

                for stream_message in state.stream_messages_for_parts(&parts) {
                    debug!(%height, %round, %valid_round, "Publishing proposal part: {stream_message:?}");

                    channels
                        .network
                        .send(NetworkMsg::PublishProposalPart(stream_message))
                        .await?;
                }
            }

            AppMsg::ExtendVote {
                height,
                round,
                reply,
                ..
            } => {
                // Deterministic payload so integration tests can assert the
                // extension travelled through consensus and sync.
                let size = state.config.test.vote_extensions.size.as_u64() as usize;
                let mut payload = format!("ext h={} r={}", height, round).into_bytes();
                if payload.len() < size {
                    payload.resize(size, 0u8);
                } else {
                    payload.truncate(size);
                }
                let extension = Some(Bytes::from(payload));

                if reply.send(extension).is_err() {
                    error!("Failed to send ExtendVote reply");
                }
            }

            AppMsg::VerifyVoteExtensions {
                extensions, reply, ..
            } => {
                if let Some(middleware) = state.middleware.as_ref() {
                    middleware.on_verify_vote_extensions(&state.ctx, extensions.len());
                }

                let results = extensions
                    .iter()
                    .map(|(address, _)| (*address, Ok(())))
                    .collect();

                if reply.send(results).is_err() {
                    error!("Failed to send VerifyVoteExtensions reply");
                }
            }
        }
    }

    // If we get there, it can only be because the channel we use to receive message
    // from consensus has been closed, meaning that the consensus actor has died.
    // We can do nothing but return an error here.
    Err(eyre!("Consensus channel closed unexpectedly"))
}
