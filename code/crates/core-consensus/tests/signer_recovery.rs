//! A validator whose signer could not answer must vote again once the signer can.
//!
//! Abstaining on a missing signature is only safe for the network while few validators do it at
//! once. When more than a third of the voting power abstains in the same round, nobody holds a
//! two-thirds majority of votes, so no round timeout is ever armed and the round cannot end by
//! itself. The only thing that can end it is the abstainers voting once their signers are back,
//! and for that the node has to try to sign its vote again.
//!
//! The rebroadcast timer is the recurring event a node in that situation still receives, so it
//! is the one this test drives.

use std::cell::{Cell, RefCell};

use arc_malachitebft_core_consensus::{
    process, Effect, Error, Input, Params, RecordKind, Resumable, Resume, SignedConsensusMsg, State,
};
use malachitebft_core_types::{
    NilOrVal, Round, SignedProposal, SignedVote, Timeout, ValuePayload, VoteExtensionPolicy,
    VoteType,
};
// The `Vote` trait, for the accessors; the concrete type of the same name comes from
// `malachitebft_test`.
use malachitebft_core_types::Vote as _;
use malachitebft_metrics::Metrics;
use malachitebft_test::utils::validators::make_validators;
use malachitebft_test::{Address, Height, Signature, TestContext, Validator, ValidatorSet, Vote};

fn run(r: Result<(), Error<TestContext>>) {
    if let Err(e) = r {
        panic!("consensus must not error while abstaining or recovering: {e}");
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
    /// Produces a signature, as a healthy signer does.
    Signs,
    /// Gives no answer: the signer is unreachable.
    Unavailable,
}

struct Recorder {
    signer: Cell<Signer>,
    sign_vote_calls: Cell<u32>,
    published_votes: Cell<u32>,
    /// The type of every vote the signer was asked for, in order.
    asked: RefCell<Vec<VoteType>>,
    /// The type of every vote sent again by a rebroadcast, without a new signature, in order.
    republished: RefCell<Vec<VoteType>>,
}

impl Recorder {
    fn new(signer: Signer) -> Self {
        Self {
            signer: Cell::new(signer),
            sign_vote_calls: Cell::new(0),
            published_votes: Cell::new(0),
            asked: RefCell::new(Vec::new()),
            republished: RefCell::new(Vec::new()),
        }
    }

    fn handle(&self, effect: Effect<TestContext>) -> Result<Resume<TestContext>, ()> {
        use Effect::*;

        Ok(match effect {
            SignVote(vote, r) => {
                self.sign_vote_calls.set(self.sign_vote_calls.get() + 1);
                self.asked.borrow_mut().push(vote.vote_type());

                match self.signer.get() {
                    Signer::Signs => r.resume_with(Some(SignedVote::new(vote, Signature::test()))),
                    Signer::Unavailable => r.resume_with(None),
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
            RepublishVote(vote, r) => {
                self.republished.borrow_mut().push(vote.vote_type());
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

#[test]
fn a_validator_votes_again_once_its_signer_recovers() {
    let validators = four_validators();
    let mut state = make_state(&validators, validators[0].address);
    let metrics = Metrics::new();
    let recorder = Recorder::new(Signer::Unavailable);

    start(&mut state, &metrics, &recorder, &validators);

    // A propose timeout is the shortest path to a vote of our own: it makes us prevote nil
    // without needing a proposal, a value, or votes from anyone else.
    let input = Input::TimeoutElapsed(Timeout::propose(Round::new(0)));
    feed(&mut state, &metrics, &recorder, input);

    assert_eq!(
        recorder.sign_vote_calls.get(),
        1,
        "the node must have asked the signer for its prevote, otherwise this test proves nothing"
    );
    assert_eq!(
        recorder.published_votes.get(),
        0,
        "the node cannot publish a vote the signer did not produce"
    );

    // The signer comes back. The next rebroadcast tick is the first event the node sees.
    recorder.signer.set(Signer::Signs);

    rebroadcast(&mut state, &metrics, &recorder);

    assert_eq!(
        recorder.sign_vote_calls.get(),
        2,
        "with its signer back, the node must ask for the prevote it could not obtain before"
    );
    assert_eq!(
        recorder.published_votes.get(),
        1,
        "the prevote obtained after recovery must be published so the round can complete"
    );
    assert!(
        state.last_signed_prevote.is_some(),
        "the recovered prevote must be recorded, so later rebroadcasts republish it"
    );
}

fn four_validators() -> Vec<Validator> {
    let entries: Vec<(Validator, _)> = make_validators([25, 25, 25, 25]).into();
    entries.into_iter().map(|(v, _)| v).collect()
}

fn feed(
    state: &mut State<TestContext>,
    metrics: &Metrics,
    recorder: &Recorder,
    input: Input<TestContext>,
) {
    run(process!(
        input: input,
        state: state,
        metrics: metrics,
        with: effect => recorder.handle(effect)
    ));
}

fn start(
    state: &mut State<TestContext>,
    metrics: &Metrics,
    recorder: &Recorder,
    validators: &[Validator],
) {
    let input = Input::StartHeight(
        Height::new(1),
        ValidatorSet::new(validators.to_vec()),
        None,
        VoteExtensionPolicy::Disabled,
    );
    feed(state, metrics, recorder, input);
}

fn rebroadcast(state: &mut State<TestContext>, metrics: &Metrics, recorder: &Recorder) {
    let input = Input::TimeoutElapsed(Timeout::rebroadcast(Round::new(0)));
    feed(state, metrics, recorder, input);
}

/// Replay `wal` the way the engine does after a restart.
fn replay(
    state: &mut State<TestContext>,
    metrics: &Metrics,
    recorder: &Recorder,
    wal: &[Input<TestContext>],
) {
    state.index_wal_entries(wal);
    for input in wal {
        feed(state, metrics, recorder, input.clone());
    }
    state.reset_entries_index();
}

#[test]
fn a_validator_keeps_asking_while_its_signer_is_down() {
    let validators = four_validators();
    let mut state = make_state(&validators, validators[0].address);
    let metrics = Metrics::new();
    let recorder = Recorder::new(Signer::Unavailable);

    start(&mut state, &metrics, &recorder, &validators);
    let input = Input::TimeoutElapsed(Timeout::propose(Round::new(0)));
    feed(&mut state, &metrics, &recorder, input);
    rebroadcast(&mut state, &metrics, &recorder);

    assert_eq!(
        recorder.sign_vote_calls.get(),
        2,
        "every rebroadcast tick asks the signer again"
    );
    assert_eq!(recorder.published_votes.get(), 0);
    assert!(
        state.pending_vote.is_some(),
        "the vote stays pending until the signer produces it"
    );

    recorder.signer.set(Signer::Signs);
    rebroadcast(&mut state, &metrics, &recorder);
    rebroadcast(&mut state, &metrics, &recorder);

    assert_eq!(
        recorder.sign_vote_calls.get(),
        3,
        "once the vote is signed, the node stops asking for it"
    );
    assert_eq!(recorder.published_votes.get(), 1);
    assert!(state.pending_vote.is_none());
}

/// The validator abstained, recorded it, and restarted while the round was still open.
#[test]
fn a_replayed_abstention_is_asked_again_once_the_signer_is_back() {
    let validators = four_validators();
    let mut state = make_state(&validators, validators[0].address);
    let metrics = Metrics::new();
    let recorder = Recorder::new(Signer::Signs);

    start(&mut state, &metrics, &recorder, &validators);
    let wal = [
        Input::TimeoutElapsed(Timeout::propose(Round::new(0))),
        Input::Abstained(RecordKind::Prevote, Round::new(0)),
    ];
    replay(&mut state, &metrics, &recorder, &wal);

    assert_eq!(
        recorder.sign_vote_calls.get(),
        0,
        "replay reproduces the recorded abstention without asking the signer"
    );

    rebroadcast(&mut state, &metrics, &recorder);

    assert_eq!(recorder.sign_vote_calls.get(), 1);
    assert_eq!(
        recorder.published_votes.get(),
        1,
        "after replay, the rebroadcast timeout asks for the vote, as on the live path"
    );
}

/// The log holds a vote of ours next to the abstention: a retry cast it before the crash. Replay
/// reuses the recorded vote, as for any vote of ours in the log.
#[test]
fn a_replayed_abstention_next_to_a_vote_of_ours_is_not_asked_again() {
    let validators = four_validators();
    let my_addr = validators[0].address;
    let mut state = make_state(&validators, my_addr);
    let metrics = Metrics::new();
    let recorder = Recorder::new(Signer::Signs);

    start(&mut state, &metrics, &recorder, &validators);
    let ours = SignedVote::new(
        Vote::new_prevote(Height::new(1), Round::new(0), NilOrVal::Nil, my_addr),
        Signature::test(),
    );
    let wal = [
        Input::TimeoutElapsed(Timeout::propose(Round::new(0))),
        Input::Abstained(RecordKind::Prevote, Round::new(0)),
        Input::Vote(ours),
    ];
    replay(&mut state, &metrics, &recorder, &wal);
    rebroadcast(&mut state, &metrics, &recorder);

    assert_eq!(
        recorder.sign_vote_calls.get(),
        0,
        "the log holds our vote for this step, so the node must not ask the signer for it again"
    );
    assert_eq!(
        recorder.published_votes.get(),
        1,
        "replay publishes the recorded prevote again"
    );
    assert_eq!(
        *recorder.republished.borrow(),
        [VoteType::Prevote],
        "the rebroadcast sends the recorded prevote again, without a new signature"
    );
}

/// A nil prevote from each of the other validators: a polka for nil, which moves us to precommit.
fn polka_nil(
    state: &mut State<TestContext>,
    metrics: &Metrics,
    recorder: &Recorder,
    validators: &[Validator],
) {
    for validator in &validators[1..] {
        let prevote = SignedVote::new(
            Vote::new_prevote(
                Height::new(1),
                Round::new(0),
                NilOrVal::Nil,
                validator.address,
            ),
            Signature::test(),
        );
        feed(state, metrics, recorder, Input::Vote(prevote));
    }
}

/// Asking for an earlier step after signing a later one gets `WatermarkViolation` from a signer
/// with watermarks, which pages as a would-be double-sign.
#[test]
fn a_vote_signed_at_a_later_step_ends_the_retry() {
    let validators = four_validators();
    let mut state = make_state(&validators, validators[0].address);
    let metrics = Metrics::new();
    let recorder = Recorder::new(Signer::Unavailable);

    start(&mut state, &metrics, &recorder, &validators);
    let input = Input::TimeoutElapsed(Timeout::propose(Round::new(0)));
    feed(&mut state, &metrics, &recorder, input);

    recorder.signer.set(Signer::Signs);
    polka_nil(&mut state, &metrics, &recorder, &validators);
    rebroadcast(&mut state, &metrics, &recorder);

    assert_eq!(
        *recorder.asked.borrow(),
        [VoteType::Prevote, VoteType::Precommit],
        "once the precommit is signed, the prevote must not be asked for again"
    );
}

#[test]
fn an_abstention_at_a_later_step_replaces_the_pending_vote() {
    let validators = four_validators();
    let mut state = make_state(&validators, validators[0].address);
    let metrics = Metrics::new();
    let recorder = Recorder::new(Signer::Unavailable);

    start(&mut state, &metrics, &recorder, &validators);
    let input = Input::TimeoutElapsed(Timeout::propose(Round::new(0)));
    feed(&mut state, &metrics, &recorder, input);
    polka_nil(&mut state, &metrics, &recorder, &validators);

    recorder.signer.set(Signer::Signs);
    rebroadcast(&mut state, &metrics, &recorder);

    assert_eq!(
        *recorder.asked.borrow(),
        [VoteType::Prevote, VoteType::Precommit, VoteType::Precommit],
        "the retry asks for the precommit, the latest step, not the prevote"
    );
    assert_eq!(recorder.published_votes.get(), 1);
}

/// Before the crash: the node abstained from its prevote, and a retry signed it. After replay,
/// the rebroadcast timeout must send that prevote again, as it does for a vote signed at the
/// first attempt.
#[test]
fn replay_with_a_retried_vote_rebroadcasts_it() {
    let validators = four_validators();
    let my_addr = validators[0].address;
    let mut state = make_state(&validators, my_addr);
    let metrics = Metrics::new();
    let recorder = Recorder::new(Signer::Signs);

    start(&mut state, &metrics, &recorder, &validators);
    let ours = SignedVote::new(
        Vote::new_prevote(Height::new(1), Round::new(0), NilOrVal::Nil, my_addr),
        Signature::test(),
    );
    let wal = [
        Input::TimeoutElapsed(Timeout::propose(Round::new(0))),
        Input::Abstained(RecordKind::Prevote, Round::new(0)),
        Input::Vote(ours.clone()),
    ];
    replay(&mut state, &metrics, &recorder, &wal);

    assert_eq!(
        state.last_signed_prevote,
        Some(ours),
        "the recorded prevote must be the one that the rebroadcast timeout sends again"
    );
    assert!(state.pending_vote.is_none());
}

/// Before the crash: the node abstained from its prevote, then from its precommit, and a retry
/// signed the precommit. The log has an abstention without a vote for the prevote, and an
/// abstention next to a vote of ours for the precommit. The precommit is the latest step, and its
/// vote is out already, so nothing must be asked for after replay.
#[test]
fn replay_with_a_retried_precommit_does_not_ask_for_the_prevote() {
    let validators = four_validators();
    let my_addr = validators[0].address;
    let mut state = make_state(&validators, my_addr);
    let metrics = Metrics::new();
    let recorder = Recorder::new(Signer::Signs);

    start(&mut state, &metrics, &recorder, &validators);

    let mut wal = vec![
        Input::TimeoutElapsed(Timeout::propose(Round::new(0))),
        Input::Abstained(RecordKind::Prevote, Round::new(0)),
    ];
    for validator in &validators[1..] {
        wal.push(Input::Vote(SignedVote::new(
            Vote::new_prevote(
                Height::new(1),
                Round::new(0),
                NilOrVal::Nil,
                validator.address,
            ),
            Signature::test(),
        )));
    }
    wal.push(Input::Abstained(RecordKind::Precommit, Round::new(0)));
    wal.push(Input::Vote(SignedVote::new(
        Vote::new_precommit(Height::new(1), Round::new(0), NilOrVal::Nil, my_addr),
        Signature::test(),
    )));

    replay(&mut state, &metrics, &recorder, &wal);

    assert!(
        recorder.asked.borrow().is_empty(),
        "replay reproduces both abstentions without asking the signer"
    );

    rebroadcast(&mut state, &metrics, &recorder);

    assert_eq!(
        *recorder.asked.borrow(),
        [],
        "the precommit of this round is out already, so the prevote must not be asked for"
    );
    assert_eq!(
        *recorder.republished.borrow(),
        [VoteType::Precommit],
        "the rebroadcast sends the recorded precommit again, without a new signature"
    );
}
