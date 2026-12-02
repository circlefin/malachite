use malachitebft_core_driver::Input as DriverInput;
use malachitebft_core_driver::Output as DriverOutput;
use malachitebft_core_types::{NilOrVal, VoteType};

use crate::handle::decide::decide;
use crate::handle::on_proposal;
use crate::handle::signature::{sign_or_replay_proposal, sign_or_replay_vote, sign_vote};
use crate::handle::vote::on_vote;
use crate::params::HIDDEN_LOCK_ROUND;
use crate::prelude::*;
use crate::types::{
    LivenessMsg, {LocallyProposedValue, SignedConsensusMsg},
};
use crate::util::pretty::PrettyVal;
use crate::Role;

use super::propose::on_propose;

#[async_recursion]
pub async fn apply_driver_input<Ctx>(
    co: &Co<Ctx>,
    state: &mut State<Ctx>,
    metrics: &Metrics,
    input: DriverInput<Ctx>,
) -> Result<(), Error<Ctx>>
where
    Ctx: Context,
{
    match &input {
        DriverInput::NewRound(height, round, proposer) => {
            #[cfg(feature = "metrics")]
            metrics.round.set(round.as_i64());

            // Publishing the round certificate upon entering round > 0
            // is part of the new round synchronization mechanism, which
            // ensures all validators advance through rounds even in the
            // presence of asynchrony or Byzantine behavior. Moreover,
            // it guarantees that after GST, all correct replicas will receive
            // the round certificate and enter the same round within bounded time.
            if round > &Round::new(0) && state.is_active_validator() {
                match state.driver.round_certificate() {
                    Some(cert) if cert.enter_round == *round => {
                        info!(
                            certificate_height = %cert.certificate.height,
                            certificate_enter_round = %cert.enter_round,
                            certificate_number_of_votes = cert.certificate.round_signatures.len(),
                            "Sending round certificate"
                        );
                        perform!(
                            co,
                            Effect::PublishLivenessMsg(
                                LivenessMsg::SkipRoundCertificate(cert.certificate.clone()),
                                Default::default()
                            )
                        );
                    }
                    // Entering round > 0 without a fresh round certificate
                    // means the new round was not justified by a 2f+1 quorum
                    // we can broadcast.
                    // FIXME: we probably should not allow entering a round
                    // without the associated certificate to broadcast.
                    Some(cert) => warn!(
                        %round,
                        certificate_enter_round = %cert.enter_round,
                        "Stale RoundCertificate; not broadcasting"
                    ),
                    None => warn!(%round, "Missing RoundCertificate; not broadcasting"),
                }
            }

            let role = if state.address() == proposer {
                Role::Proposer
            } else if state.is_active_validator() {
                Role::Validator
            } else {
                Role::None
            };

            info!(%height, %round, %proposer, ?role, "Starting new round");

            state.last_signed_prevote = None;
            state.last_signed_precommit = None;
            state.pending_vote = None;

            perform!(co, Effect::CancelAllTimeouts(Default::default()));
            perform!(
                co,
                Effect::StartRound(
                    *height,
                    *round,
                    proposer.clone(),
                    role,
                    state.value_admission(),
                    Default::default()
                )
            );

            // Schedule rebroadcast timer
            let timeout = Timeout::rebroadcast(*round);
            perform!(co, Effect::ScheduleTimeout(timeout, Default::default()));
        }

        DriverInput::ProposeValue(round, _) => {
            perform!(
                co,
                Effect::CancelTimeout(Timeout::propose(*round), Default::default())
            );
        }

        DriverInput::Proposal(proposal, _validity) => {
            if proposal.height() != state.driver.height() {
                warn!(
                    "Received proposal for wrong height {}, current height: {}",
                    proposal.height(),
                    state.driver.height()
                );

                return Ok(());
            }
        }

        DriverInput::Vote(ref vote) => {
            if vote.height() != state.driver.height() {
                warn!(
                    "Received vote for wrong height {}, current height: {}",
                    vote.height(),
                    state.driver.height()
                );

                return Ok(());
            }

            #[cfg(feature = "metrics")]
            if state.finalization_period && vote.vote_type() == VoteType::Precommit {
                if let Some((decided_round, decided_value)) = state.driver.decided_value() {
                    if vote.round() == decided_round
                        && *vote.value() == NilOrVal::Val(decided_value.id())
                    {
                        metrics.additional_precommits.inc();
                    }
                }
            }
        }

        DriverInput::CommitCertificate(certificate) => {
            if certificate.height != state.driver.height() {
                warn!(
                    "Received commit certificate for wrong height {}, current height: {}",
                    certificate.height,
                    state.driver.height()
                );

                return Ok(());
            }
        }

        DriverInput::PolkaCertificate(certificate) => {
            if certificate.height != state.driver.height() {
                warn!(
                    "Received polka certificate for wrong height {}, current height: {}",
                    certificate.height,
                    state.driver.height()
                );

                return Ok(());
            }
        }

        DriverInput::TimeoutElapsed(_) => (),

        DriverInput::SyncDecision(proposal) => {
            if proposal.height() != state.driver.height() {
                warn!(
                    "Received sync decision for wrong height {}, current height: {}",
                    proposal.height(),
                    state.driver.height()
                );

                return Ok(());
            }
        }
    }

    // Record the step we were in
    let prev_step = state.driver.step();

    let outputs = state
        .driver
        .process(input)
        .map_err(|e| Error::DriverProcess(e))?;

    // Record the step we are now at
    let new_step = state.driver.step();

    // If the step has changed, update the metrics
    if prev_step != new_step {
        debug!(step.previous = ?prev_step, step.new = ?new_step, "Transitioned to new step");

        if let Some(valid) = &state.driver.valid_value() {
            if state.driver.step_is_propose() {
                info!(
                    round = %valid.round,
                    "Entering Propose step with a valid value"
                );
            }
        }

        #[cfg(feature = "metrics")]
        {
            metrics.step_end(prev_step);
            metrics.step_start(new_step);
        }
    }

    if prev_step != new_step && state.driver.step_is_prevote() {
        // Cancel the Propose timeout since we have moved from Propose to Prevote
        perform!(
            co,
            Effect::CancelTimeout(Timeout::propose(state.driver.round()), Default::default())
        );
    }

    process_driver_outputs(co, state, metrics, outputs).await?;

    Ok(())
}

async fn process_driver_outputs<Ctx>(
    co: &Co<Ctx>,
    state: &mut State<Ctx>,
    metrics: &Metrics,
    outputs: Vec<DriverOutput<Ctx>>,
) -> Result<(), Error<Ctx>>
where
    Ctx: Context,
{
    for output in outputs {
        process_driver_output(co, state, metrics, output).await?;
    }

    Ok(())
}

async fn process_driver_output<Ctx>(
    co: &Co<Ctx>,
    state: &mut State<Ctx>,
    metrics: &Metrics,
    output: DriverOutput<Ctx>,
) -> Result<(), Error<Ctx>>
where
    Ctx: Context,
{
    match output {
        DriverOutput::NewRound(height, round) => {
            let proposer = state.get_proposer(height, round);
            apply_driver_input(
                co,
                state,
                metrics,
                DriverInput::NewRound(height, round, proposer.clone()),
            )
            .await
        }

        DriverOutput::Propose(proposal) => {
            info!(
                id = %proposal.value().id(),
                height = %proposal.height(),
                round = %proposal.round(),
                "Proposing value"
            );

            // Only sign and publish if we're an active validator
            if state.is_active_validator() {
                let (height, round) = (proposal.height(), proposal.round());

                // A refusal is an answer from a healthy signer, not a failure, so it must not
                // reach the error path.
                // This also skips polka certificate, restreaming, and the `MissingPolkaCertificate`
                // check.
                let Some(signed_proposal) =
                    sign_or_replay_proposal(co, state, proposal.clone()).await?
                else {
                    warn!(%height, %round, "Abstaining from our proposal at this round");

                    // A re-proposal carries no propose timeout: the proposer expects to leave
                    // `Step::Propose` when its own proposal is fed back, which we just skipped.
                    // Nothing else arms it — a first proposal takes the other path, which
                    // schedules its own.
                    if proposal.pol_round().is_defined() {
                        perform!(
                            co,
                            Effect::ScheduleTimeout(Timeout::propose(round), Default::default())
                        );
                    }

                    return Ok(());
                };

                // When the proposed value is a re-proposal (i.e., it has a pol_round),
                // publishing the polka certificate of the re-proposed value
                // ensures all validators receive it, which is necessary for
                // them to accept the re-proposed value. It goes out ahead of the value so that
                // a peer which has not assembled the polka from prevotes holds the certificate
                // by the time the value reaches it.
                if signed_proposal.pol_round().is_defined() {
                    let polka_certificate = state
                        .polka_certificate(proposal.pol_round(), &proposal.value().id())
                        .ok_or_else(|| {
                            Error::MissingPolkaCertificate(
                                state.driver.height(),
                                proposal.pol_round(),
                                proposal.value().id().clone(),
                                "reproposal",
                            )
                        })?
                        .clone();

                    perform!(
                        co,
                        Effect::PublishLivenessMsg(
                            LivenessMsg::PolkaCertificate(polka_certificate),
                            Default::default()
                        )
                    );

                    perform!(
                        co,
                        Effect::RestreamProposal(
                            signed_proposal.height(),
                            signed_proposal.round(),
                            signed_proposal.pol_round(),
                            signed_proposal.validator_address().clone(),
                            signed_proposal.value().id(),
                            Default::default()
                        )
                    );
                }

                on_proposal(co, state, metrics, signed_proposal.clone()).await?;

                perform!(
                    co,
                    Effect::PublishConsensusMsg(
                        SignedConsensusMsg::Proposal(signed_proposal),
                        Default::default()
                    )
                );
            }

            Ok(())
        }

        DriverOutput::Vote(vote) => {
            // Upon locking, in addition to publishing a Precommit message,
            // a validator must request the application to restream the proposal,
            // publish the proposal message, and publish the polka certificate.
            // In other words, it must ensure that all validators receive the same events
            // that led it to lock a value. Together with the timeout mechanisms,
            // this guarantees that after GST, all correct validators will update
            // their validValue and validRound to these values in this round.
            // As a result, Malachite ensures liveness, because all validators
            // will be aware of the most recently locked value, and whichever validator
            // becomes the leader in one of the following rounds will propose a value
            // that all correct validators can accept.
            // Importantly, this mechanism does not need to be enabled from round 0,
            // as it is expensive; it can be activated from any round as a last-resort
            // backup to guarantee liveness.
            if let (VoteType::Precommit, NilOrVal::Val(value_id)) = (vote.vote_type(), vote.value())
            {
                if state.driver.round() >= HIDDEN_LOCK_ROUND && state.is_active_validator() {
                    if let Some((signed_proposal, Validity::Valid)) = state
                        .driver
                        .proposal_and_validity_for_round_and_value(vote.round(), value_id.clone())
                    {
                        // The certificate goes out ahead of the value so that a peer which has
                        // not assembled the polka from prevotes holds it by the time the value
                        // reaches it.
                        let polka_certificate = state
                            .polka_certificate(vote.round(), value_id)
                            .ok_or_else(|| {
                                Error::MissingPolkaCertificate(
                                    state.driver.height(),
                                    vote.round(),
                                    value_id.clone(),
                                    "precommit",
                                )
                            })?
                            .clone();

                        perform!(
                            co,
                            Effect::PublishLivenessMsg(
                                LivenessMsg::PolkaCertificate(polka_certificate),
                                Default::default()
                            )
                        );

                        perform!(
                            co,
                            Effect::RestreamProposal(
                                signed_proposal.height(),
                                signed_proposal.round(),
                                signed_proposal.pol_round(),
                                signed_proposal.validator_address().clone(),
                                signed_proposal.value().id(),
                                Default::default()
                            )
                        );

                        perform!(
                            co,
                            Effect::PublishConsensusMsg(
                                SignedConsensusMsg::Proposal(signed_proposal.clone()),
                                Default::default()
                            )
                        );
                    }
                }
            }

            if state.is_active_validator() {
                info!(
                    vote_type = ?vote.vote_type(),
                    value = %PrettyVal(vote.value().as_ref()),
                    round = %vote.round(),
                    "Voting",
                );

                let extended_vote = extend_vote(co, state, vote).await?;
                let (vote_type, vote_height, vote_round) = (
                    extended_vote.vote_type(),
                    extended_vote.height(),
                    extended_vote.round(),
                );

                // If the log holds our vote for this step next to the abstention, do not sign it
                // again: rebroadcast it, and drop any pending earlier step.
                let recorded = state.replay_index.recorded_vote(&extended_vote).cloned();

                // A refusal is an answer from a healthy signer, not a failure, so it must not
                // reach the error path.
                let Some(signed_vote) =
                    sign_or_replay_vote(co, state, extended_vote.clone()).await?
                else {
                    warn!(
                        vote_type = ?vote_type,
                        height = %vote_height,
                        round = %vote_round,
                        "Abstaining from our vote at this round",
                    );

                    if let Some(recorded) = recorded {
                        state.pending_vote = None;
                        state.set_last_vote(recorded);
                    } else {
                        // When more than a third of the voting power abstains, the round cannot
                        // end without our vote, so the rebroadcast timeout asks the signer again.
                        state.pending_vote = Some(extended_vote);
                    }

                    return Ok(());
                };

                state.pending_vote = None;

                on_vote(co, state, metrics, signed_vote.clone()).await?;

                perform!(
                    co,
                    Effect::PublishConsensusMsg(
                        SignedConsensusMsg::Vote(signed_vote.clone()),
                        Default::default()
                    )
                );

                state.set_last_vote(signed_vote);

                // Schedule rebroadcast timer
                let timeout = Timeout::rebroadcast(state.driver.round());
                perform!(co, Effect::ScheduleTimeout(timeout, Default::default()));
            }

            Ok(())
        }

        DriverOutput::Decide(consensus_round, proposal) => {
            info!(
                round = %consensus_round,
                height = %proposal.height(),
                value = %proposal.value().id(),
                "Decided",
            );

            decide(co, state, metrics).await?;

            Ok(())
        }

        DriverOutput::ScheduleTimeout(timeout) => {
            info!(round = %timeout.round, step = ?timeout.kind, "Scheduling timeout");

            perform!(co, Effect::ScheduleTimeout(timeout, Default::default()));

            Ok(())
        }

        DriverOutput::GetValue(height, round, timeout) => {
            // Only request values if we're an active validator
            if state.is_active_validator() {
                if let Some(full_proposal) =
                    state.full_proposal_at_round_and_proposer(&height, round, state.address())
                {
                    info!(%height, %round, "Using already existing value");

                    let local_value = LocallyProposedValue {
                        height: full_proposal.proposal.height(),
                        round: full_proposal.proposal.round(),
                        value: full_proposal.builder_value.clone(),
                    };

                    on_propose(co, state, metrics, local_value).await?;
                } else {
                    info!(%height, %round, "Requesting value from application");

                    perform!(
                        co,
                        Effect::GetValue(height, round, timeout, Default::default())
                    );
                }
            }

            Ok(())
        }
    }
}

/// Ask the signer again for the vote of this round that we abstained from.
///
/// This is the same vote, not a re-derived one: if the signer signed it before but its answer was
/// lost, the signer produces the same message again, which is not an equivocation. The
/// abstention stays in the write-ahead log, so a replay does not sign this vote again but
/// rebroadcasts it.
pub async fn retry_pending_vote<Ctx>(
    co: &Co<Ctx>,
    state: &mut State<Ctx>,
    metrics: &Metrics,
) -> Result<(), Error<Ctx>>
where
    Ctx: Context,
{
    let Some(vote) = state.pending_vote.take() else {
        return Ok(());
    };

    info!(
        vote_type = ?vote.vote_type(),
        height = %vote.height(),
        round = %vote.round(),
        "Asking the signer again for the vote we abstained from",
    );

    let Some(signed_vote) = sign_vote(co, vote.clone()).await? else {
        state.pending_vote = Some(vote);
        return Ok(());
    };

    // As for a vote signed at the first attempt, in `process_driver_output`.
    on_vote(co, state, metrics, signed_vote.clone()).await?;

    perform!(
        co,
        Effect::PublishConsensusMsg(
            SignedConsensusMsg::Vote(signed_vote.clone()),
            Default::default()
        )
    );

    state.set_last_vote(signed_vote);

    Ok(())
}

async fn extend_vote<Ctx: Context>(
    co: &Co<Ctx>,
    state: &State<Ctx>,
    vote: Ctx::Vote,
) -> Result<Ctx::Vote, Error<Ctx>> {
    let VoteType::Precommit = vote.vote_type() else {
        return Ok(vote);
    };

    let NilOrVal::Val(value_id) = vote.value().as_ref().cloned() else {
        return Ok(vote);
    };

    if state.vote_extension_policy.is_disabled() {
        return Ok(vote);
    }

    if let Some(extension) = state.recovered_vote_extension(vote.round(), &value_id) {
        debug!(
            height = %vote.height(),
            round = %vote.round(),
            value = %value_id,
            "Reusing vote extension recovered from the WAL"
        );
        return Ok(vote.extend(extension.clone()));
    }

    let extension = perform!(
        co,
        Effect::ExtendVote(
            vote.height(),
            vote.round(),
            value_id.clone(),
            state.vote_extension_policy,
            Default::default(),
        ),
        Resume::VoteExtension(extension) => extension);

    let Some(extension) = extension else {
        return Err(Error::VoteExtensionRequired(
            vote.height(),
            vote.round(),
            value_id,
        ));
    };

    Ok(vote.extend(extension))
}
