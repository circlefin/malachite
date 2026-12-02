//! A signing refusal must abstain, not stop the node.
//!
//! A remote signer that enforces a monotonic watermark can decline a vote while being perfectly
//! healthy — at a promotion it refuses the heights and rounds the other replica already signed.
//! Consensus must treat that as an answer rather than a failure: stay in the round, cast nothing,
//! and let the round timeout take over.
//!
//! The subtle half is the state that a cast vote would have left behind. `set_last_vote` feeds the
//! rebroadcast timer, so setting it on a refusal would have the node republish a vote it never
//! made.

use std::cell::Cell;

use arc_malachitebft_core_consensus::{
    process, Effect, Error, Input, Params, Resumable, Resume, SignedConsensusMsg, State,
};
use malachitebft_core_types::{
    Round, SignedProposal, SignedVote, Timeout, TimeoutKind, ValuePayload, VoteExtensionPolicy,
};
use malachitebft_metrics::Metrics;
use malachitebft_test::utils::validators::make_validators;
use malachitebft_test::{Address, Height, Signature, TestContext, Validator, ValidatorSet};

/// Unlike the sibling test files, which discard this, every step here must return `Ok`.
///
/// That is the headline claim of the ticket: a refusal is an answer, so it must not surface as an
/// error. Discarding the result would let the abstain assertions below pass even if consensus had
/// errored out on the way.
fn run(r: Result<(), Error<TestContext>>) {
    if let Err(e) = r {
        panic!("consensus must not error while abstaining: {e}");
    }
}

fn make_state(validators: &[Validator], my_addr: Address) -> State<TestContext> {
    let vs = ValidatorSet::new(validators.to_vec());

    State::new(
        TestContext::new(),
        Height::new(1),
        vs,
        Params {
            address: my_addr,
            threshold_params: Default::default(),
            value_payload: ValuePayload::ProposalOnly,
            enabled: true,
        },
        1000,
        500,
    )
}

/// How the mock signer answers `Effect::SignVote`.
#[derive(Clone, Copy)]
enum Signer {
    /// Produces a signature, as a local key always does.
    Signs,
    /// Declines this vote — the watermark answer.
    Refuses,
}

#[derive(Default)]
struct Recorder {
    sign_vote_calls: Cell<u32>,
    published_votes: Cell<u32>,
    rebroadcast_timeouts: Cell<u32>,
}

impl Recorder {
    /// Forget everything observed while starting the height, so a test measures only the
    /// voting step.
    fn reset(&self) {
        self.sign_vote_calls.set(0);
        self.published_votes.set(0);
        self.rebroadcast_timeouts.set(0);
    }

    fn handle(
        &self,
        signer: Signer,
        effect: Effect<TestContext>,
    ) -> Result<Resume<TestContext>, ()> {
        use Effect::*;

        Ok(match effect {
            SignVote(vote, r) => {
                self.sign_vote_calls.set(self.sign_vote_calls.get() + 1);

                match signer {
                    Signer::Signs => r.resume_with(Some(SignedVote::new(vote, Signature::test()))),
                    Signer::Refuses => r.resume_with(None),
                }
            }
            SignProposal(proposal, r) => {
                r.resume_with(Some(SignedProposal::new(proposal, Signature::test())))
            }
            PublishConsensusMsg(msg, r) => {
                if matches!(msg, SignedConsensusMsg::Vote(_)) {
                    self.published_votes.set(self.published_votes.get() + 1);
                }
                r.resume_with(())
            }
            ScheduleTimeout(timeout, r) => {
                if timeout.kind == TimeoutKind::Rebroadcast {
                    self.rebroadcast_timeouts
                        .set(self.rebroadcast_timeouts.get() + 1);
                }
                r.resume_with(())
            }
            VerifySignature(_, _, r) => r.resume_with(true),
            ExtendVote(_, _, _, _, r) => r.resume_with(None),
            VerifyCommitCertificate(_, _, _, r)
            | VerifyPolkaCertificate(_, _, _, r)
            | VerifyRoundCertificate(_, _, _, r) => r.resume_with(Ok(())),
            _ => Resume::Continue,
        })
    }
}

/// Drive our own node to produce a prevote, and answer its signing request per `signer`.
///
/// A propose timeout is the shortest path to a vote of our own: it makes us prevote nil without
/// needing a proposal, a value, or votes from anyone else.
fn prevote_after_propose_timeout(signer: Signer) -> (Recorder, State<TestContext>) {
    let entries: Vec<(Validator, _)> = make_validators([25, 25, 25, 25]).into();
    let validators: Vec<Validator> = entries.into_iter().map(|(v, _)| v).collect();

    let my_addr = validators[0].address;
    let mut state = make_state(&validators, my_addr);
    let metrics = Metrics::new();
    let recorder = Recorder::default();

    let vs = ValidatorSet::new(validators.to_vec());

    run(process!(
        input: Input::StartHeight(
            Height::new(1),
            vs,
            None,
            VoteExtensionPolicy::Disabled
        ),
        state: &mut state,
        metrics: &metrics,
        with: effect => recorder.handle(signer, effect)
    ));

    // Starting a round arms a rebroadcast timer of its own, unconditionally and before any vote
    // exists (`handle/driver.rs`, `DriverInput::NewRound`). Drop it from the counts so the
    // assertions below speak only about what casting a vote adds.
    recorder.reset();

    run(process!(
        input: Input::TimeoutElapsed(Timeout::propose(Round::new(0))),
        state: &mut state,
        metrics: &metrics,
        with: effect => recorder.handle(signer, effect)
    ));

    (recorder, state)
}

#[test]
fn refusal_casts_no_vote_and_leaves_no_rebroadcast_state() {
    let (recorder, state) = prevote_after_propose_timeout(Signer::Refuses);

    assert_eq!(
        recorder.sign_vote_calls.get(),
        1,
        "the node must actually have reached the signer, otherwise this test proves nothing"
    );
    assert_eq!(
        recorder.published_votes.get(),
        0,
        "a refused vote must not be published"
    );
    assert_eq!(
        recorder.rebroadcast_timeouts.get(),
        0,
        "casting no vote arms no further rebroadcast timer; the one from round start remains, \
         and it finds nothing of ours to republish because `last_signed_prevote` is unset"
    );
    assert!(
        state.last_signed_prevote.is_none(),
        "last_signed_prevote must stay unset: the rebroadcast timeout republishes it, which would \
         put a vote we never cast on the wire"
    );
    assert!(
        state.last_signed_precommit.is_none(),
        "a refused prevote must not leave a precommit behind either"
    );
}

#[test]
fn a_signed_vote_is_still_published_and_arms_rebroadcast() {
    let (recorder, state) = prevote_after_propose_timeout(Signer::Signs);

    assert_eq!(
        recorder.sign_vote_calls.get(),
        1,
        "the same path reaches the signer whether or not it refuses"
    );
    assert_eq!(
        recorder.published_votes.get(),
        1,
        "a signed vote is published, as before"
    );
    assert_eq!(
        recorder.rebroadcast_timeouts.get(),
        1,
        "a signed vote arms a rebroadcast timer of its own, as before"
    );
    assert!(
        state.last_signed_prevote.is_some(),
        "a signed prevote is recorded for rebroadcast, as before"
    );
}
