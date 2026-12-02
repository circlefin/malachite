//! A local precommit is produced on the consensus vote-output path. A conflicting
//! vote for an earlier round, received after that precommit, is still compared
//! with the vote already stored for that round and recorded as equivocation.

use std::vec::Vec;

use arc_malachitebft_core_consensus::{
    process, Effect, Error, Input, Params, ProposedValue, Resumable, Resume, SignedConsensusMsg,
    State, ValuePayload,
};
use malachitebft_core_types::{
    NilOrVal, PolkaCertificate, Round, SignedProposal, SignedVote, Validity, ValueOrigin, VoteType,
};
use malachitebft_metrics::Metrics;
use malachitebft_test::utils::validators::make_validators;
use malachitebft_test::{
    Address, Height, Proposal, Signature, TestContext, Validator, ValidatorSet, Value, ValueId,
    Vote,
};

/// Voting powers totalling 7: `v2` alone reaches the f+1 honest threshold (3), and
/// `v1 + v2` reaches 5, which clears the 2/3 quorum (> 4.66).
const VOTING_POWER: [u64; 3] = [2, 3, 2];

#[derive(Default)]
struct Captured {
    published_votes: Vec<SignedVote<TestContext>>,
}

fn handle_effect(
    effect: Effect<TestContext>,
    cap: &mut Captured,
) -> Result<Resume<TestContext>, ()> {
    use Effect::*;
    Ok(match effect {
        VerifySignature(_, _, r) => r.resume_with(true),
        VerifyPolkaCertificate(_, _, _, r) => r.resume_with(Ok(())),
        VerifyRoundCertificate(_, _, _, r) => r.resume_with(Ok(())),
        VerifyCommitCertificate(_, _, _, r) => r.resume_with(Ok(())),
        SignVote(vote, r) => r.resume_with(Some(SignedVote::new(vote, Signature::test()))),
        SignProposal(proposal, r) => {
            r.resume_with(Some(SignedProposal::new(proposal, Signature::test())))
        }
        WalAppend(_, _, r) => r.resume_with(()),
        PublishConsensusMsg(msg, r) => {
            if let SignedConsensusMsg::Vote(vote) = &msg {
                cap.published_votes.push(vote.clone());
            }
            r.resume_with(())
        }
        ExtendVote(_, _, _, _, r) => r.resume_with(None),
        VerifyVoteExtension(_, _, _, _, _, _, r) => r.resume_with(Ok(())),
        _ => Resume::Continue,
    })
}

fn drive(
    state: &mut State<TestContext>,
    inputs: Vec<Input<TestContext>>,
    cap: &mut Captured,
    metrics: &Metrics,
) {
    for input in inputs {
        let result: Result<(), Error<TestContext>> = process!(
            input: input,
            state: state,
            metrics: metrics,
            with: e => handle_effect(e, cap)
        );
        result.expect("consensus input");
    }
}

fn make_state(validators: &[Validator], my_addr: Address) -> State<TestContext> {
    State::new(
        TestContext::new(),
        Height::new(1),
        ValidatorSet::new(validators.to_vec()),
        Params {
            address: my_addr,
            threshold_params: Default::default(),
            value_payload: ValuePayload::ProposalAndParts,
            enabled: true,
        },
        1000,
        1000,
    )
}

fn prevote(addr: Address, round: u32, value_id: NilOrVal<ValueId>) -> SignedVote<TestContext> {
    SignedVote::new(
        Vote::new_prevote(Height::new(1), Round::new(round), value_id, addr),
        Signature::test(),
    )
}

fn precommit(addr: Address, round: u32, value_id: NilOrVal<ValueId>) -> SignedVote<TestContext> {
    SignedVote::new(
        Vote::new_precommit(Height::new(1), Round::new(round), value_id, addr),
        Signature::test(),
    )
}

fn vote_evidence_count(state: &State<TestContext>, addr: Address) -> usize {
    state
        .driver
        .votes()
        .evidence()
        .get(&addr)
        .map(|v: &Vec<_>| v.len())
        .unwrap_or(0)
}

#[test]
fn earlier_round_equivocation_recorded_after_local_precommit() {
    let validators: Vec<_> = make_validators(VOTING_POWER)
        .into_iter()
        .map(|(v, _)| v)
        .collect();
    let v1 = validators[0].address;
    let v2 = validators[1].address;
    let v3 = validators[2].address;
    let value_x = Value::new(0x1111);
    let value_y = Value::new(0x2222);
    let value_z = Value::new(0x3333);
    let value_x_id = value_x.id();
    let value_y_id = value_y.id();
    let value_z_id = value_z.id();

    let mut state = make_state(&validators, v3);
    let mut cap = Captured::default();
    let metrics = Metrics::new();

    // Round 0 records v1's prevote for X. A precommit from v2 in round 1 is enough
    // to skip there; v2 has not prevoted in round 1, so the later polka can tally.
    drive(
        &mut state,
        vec![
            Input::StartHeight(
                Height::new(1),
                ValidatorSet::new(validators.clone()),
                None,
                Default::default(),
            ),
            Input::Vote(prevote(v1, 0, NilOrVal::Val(value_x_id))),
            Input::Vote(precommit(v2, 1, NilOrVal::Nil)),
        ],
        &mut cap,
        &metrics,
    );

    assert_eq!(state.round(), Round::new(1));
    assert!(state.driver.votes().per_round(Round::new(0)).is_some());

    // v2 proposes Z in round 1. The value completes the proposal, so we prevote Z,
    // and the polka for Z makes us precommit. That precommit is the local vote
    // the consensus output path handles.
    drive(
        &mut state,
        vec![
            Input::Proposal(SignedProposal::new(
                Proposal::new(
                    Height::new(1),
                    Round::new(1),
                    value_z.clone(),
                    Round::Nil,
                    v2,
                ),
                Signature::test(),
            )),
            Input::ProposedValue(
                ProposedValue {
                    height: Height::new(1),
                    round: Round::new(1),
                    valid_round: Round::Nil,
                    proposer: v2,
                    value: value_z,
                    validity: Validity::Valid,
                },
                ValueOrigin::Consensus,
            ),
            Input::PolkaCertificate(PolkaCertificate::new(
                Height::new(1),
                Round::new(1),
                value_z_id,
                vec![
                    prevote(v1, 1, NilOrVal::Val(value_z_id)),
                    prevote(v2, 1, NilOrVal::Val(value_z_id)),
                ],
            )),
        ],
        &mut cap,
        &metrics,
    );

    assert!(
        state.driver.step_is_precommit(),
        "the local node must precommit before the earlier-round conflict arrives"
    );
    assert!(
        cap.published_votes.iter().any(|vote| {
            vote.message.typ == VoteType::Precommit
                && vote.message.round == Round::new(1)
                && vote.message.validator_address == v3
                && matches!(vote.message.value, NilOrVal::Val(id) if id == value_z_id)
        }),
        "the round-1 precommit must be published, got {:?}",
        cap.published_votes
    );

    drive(
        &mut state,
        vec![Input::Vote(prevote(v1, 0, NilOrVal::Val(value_y_id)))],
        &mut cap,
        &metrics,
    );

    assert_eq!(
        vote_evidence_count(&state, v1),
        1,
        "a conflicting vote for an earlier round must still record evidence"
    );
    assert!(
        state.driver.votes().per_round(Round::new(0)).is_some(),
        "earlier-round votes remain in a live tally"
    );
}
