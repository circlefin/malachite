//! Tests for reconstructing the signed votes carried by a certificate.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use super::{CommitCertificate, PolkaCertificate, RoundCertificate, RoundCertificateType};
use crate::{
    Address, Context, Height, NilOrVal, Proposal, ProposalPart, Round, SignedExtension, SignedVote,
    SigningScheme, Timeout, Timeouts, Validator, ValidatorSet, Value, Vote, VoteType, VotingPower,
};

// Keep this fixture local: the workspace TestContext depends on this crate and
// would introduce a second copy of its Context trait in a unit test.
#[derive(Clone, Debug, Default)]
struct TestContext;

#[derive(Clone, Debug, Eq, PartialEq)]
struct TestProposal {
    height: u64,
    round: Round,
    value: u64,
    pol_round: Round,
    address: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TestValidator {
    address: u8,
    public_key: u8,
    voting_power: VotingPower,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TestValidatorSet {
    validator: TestValidator,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TestVote {
    height: u64,
    round: Round,
    value_id: NilOrVal<u64>,
    vote_type: VoteType,
    address: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TestSigningScheme;

#[derive(Clone, Copy, Debug)]
struct TestDecodingError;

impl fmt::Display for TestDecodingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid test encoding")
    }
}

impl Address for u8 {}

impl Height for u64 {
    const ZERO: Self = 0;
    const INITIAL: Self = 1;

    fn increment_by(&self, n: u64) -> Self {
        self.saturating_add(n)
    }

    fn decrement_by(&self, n: u64) -> Option<Self> {
        self.checked_sub(n)
    }

    fn as_u64(&self) -> u64 {
        *self
    }
}

impl Value for u64 {
    type Id = u64;

    fn id(&self) -> Self::Id {
        *self
    }
}

impl SigningScheme for TestSigningScheme {
    type DecodingError = TestDecodingError;
    type Signature = u8;
    type PublicKey = u8;
    type PrivateKey = u8;

    fn decode_signature(bytes: &[u8]) -> Result<Self::Signature, Self::DecodingError> {
        bytes.first().copied().ok_or(TestDecodingError)
    }

    fn encode_signature(signature: &Self::Signature) -> Vec<u8> {
        vec![*signature]
    }

    fn decode_public_key(bytes: &[u8]) -> Result<Self::PublicKey, Self::DecodingError> {
        bytes.first().copied().ok_or(TestDecodingError)
    }

    fn encode_public_key(public_key: &Self::PublicKey) -> Vec<u8> {
        vec![*public_key]
    }
}

impl ProposalPart<TestContext> for () {
    fn is_first(&self) -> bool {
        false
    }

    fn is_last(&self) -> bool {
        false
    }
}

impl Proposal<TestContext> for TestProposal {
    fn height(&self) -> u64 {
        self.height
    }

    fn round(&self) -> Round {
        self.round
    }

    fn value(&self) -> &u64 {
        &self.value
    }

    fn take_value(self) -> u64 {
        self.value
    }

    fn pol_round(&self) -> Round {
        self.pol_round
    }

    fn validator_address(&self) -> &u8 {
        &self.address
    }
}

impl Validator<TestContext> for TestValidator {
    fn address(&self) -> &u8 {
        &self.address
    }

    fn public_key(&self) -> &u8 {
        &self.public_key
    }

    fn voting_power(&self) -> VotingPower {
        self.voting_power
    }
}

impl ValidatorSet<TestContext> for TestValidatorSet {
    fn count(&self) -> usize {
        1
    }

    fn total_voting_power(&self) -> VotingPower {
        self.validator.voting_power
    }

    fn get_by_address(&self, address: &u8) -> Option<&TestValidator> {
        (address == &self.validator.address).then_some(&self.validator)
    }

    fn get_by_index(&self, index: usize) -> Option<&TestValidator> {
        (index == 0).then_some(&self.validator)
    }
}

impl Timeouts<TestContext> for () {
    fn duration_for(&self, _timeout: Timeout) -> Duration {
        Duration::ZERO
    }
}

impl Vote<TestContext> for TestVote {
    fn height(&self) -> u64 {
        self.height
    }

    fn round(&self) -> Round {
        self.round
    }

    fn value(&self) -> &NilOrVal<u64> {
        &self.value_id
    }

    fn take_value(self) -> NilOrVal<u64> {
        self.value_id
    }

    fn vote_type(&self) -> VoteType {
        self.vote_type
    }

    fn validator_address(&self) -> &u8 {
        &self.address
    }

    fn extension(&self) -> Option<&SignedExtension<TestContext>> {
        None
    }

    fn take_extension(&mut self) -> Option<SignedExtension<TestContext>> {
        None
    }

    fn extend(self, _extension: SignedExtension<TestContext>) -> Self {
        self
    }
}

impl Context for TestContext {
    type Address = u8;
    type Height = u64;
    type ProposalPart = ();
    type Proposal = TestProposal;
    type Validator = TestValidator;
    type ValidatorSet = TestValidatorSet;
    type Timeouts = ();
    type Value = u64;
    type Vote = TestVote;
    type Extension = ();
    type SigningScheme = TestSigningScheme;

    fn select_proposer<'a>(
        &self,
        validator_set: &'a TestValidatorSet,
        _height: u64,
        _round: Round,
    ) -> &'a TestValidator {
        &validator_set.validator
    }

    fn new_proposal(
        &self,
        height: u64,
        round: Round,
        value: u64,
        pol_round: Round,
        address: u8,
    ) -> TestProposal {
        TestProposal {
            height,
            round,
            value,
            pol_round,
            address,
        }
    }

    fn new_prevote(
        &self,
        height: u64,
        round: Round,
        value_id: NilOrVal<u64>,
        address: u8,
    ) -> TestVote {
        TestVote {
            height,
            round,
            value_id,
            vote_type: VoteType::Prevote,
            address,
        }
    }

    fn new_precommit(
        &self,
        height: u64,
        round: Round,
        value_id: NilOrVal<u64>,
        address: u8,
    ) -> TestVote {
        TestVote {
            height,
            round,
            value_id,
            vote_type: VoteType::Precommit,
            address,
        }
    }
}

fn signed_vote_with_value(
    vote_type: VoteType,
    address: u8,
    signature: u8,
    value_id: NilOrVal<u64>,
) -> SignedVote<TestContext> {
    SignedVote::new(
        TestVote {
            height: 1,
            round: Round::new(0),
            value_id,
            vote_type,
            address,
        },
        signature,
    )
}

fn signed_vote(vote_type: VoteType, address: u8, signature: u8) -> SignedVote<TestContext> {
    signed_vote_with_value(vote_type, address, signature, NilOrVal::Val(100))
}

/// `CommitCertificate::votes` reconstructs the signed precommits the
/// certificate was built from, in order.
#[test]
fn commit_certificate_votes_reconstructs_signed_precommits() {
    let expected = vec![
        signed_vote(VoteType::Precommit, 2, 20),
        signed_vote(VoteType::Precommit, 3, 30),
    ];
    let certificate = CommitCertificate::new(1, Round::new(0), 100, expected.clone());

    let reconstructed: Vec<_> = certificate.votes(&TestContext).collect();
    assert_eq!(reconstructed, expected);
}

/// `PolkaCertificate::votes` reconstructs the signed prevotes the certificate
/// was built from, in order.
#[test]
fn polka_certificate_votes_reconstructs_signed_prevotes() {
    let expected = vec![
        signed_vote(VoteType::Prevote, 2, 20),
        signed_vote(VoteType::Prevote, 3, 30),
    ];
    let certificate = PolkaCertificate::new(1, Round::new(0), 100, expected.clone());

    let reconstructed: Vec<_> = certificate.votes(&TestContext).collect();
    assert_eq!(reconstructed, expected);
}

/// `RoundCertificate::votes` reconstructs the signed votes the certificate was built
/// from, in order, preserving each signature's own vote type and value.
#[test]
fn round_certificate_votes_reconstructs_signed_votes_of_either_type() {
    let expected = vec![
        signed_vote_with_value(VoteType::Prevote, 2, 20, NilOrVal::Val(100)),
        signed_vote_with_value(VoteType::Precommit, 3, 30, NilOrVal::Nil),
    ];
    let certificate = RoundCertificate::new_from_votes(
        1,
        Round::new(0),
        RoundCertificateType::Precommit,
        expected.clone(),
    );

    let reconstructed: Vec<_> = certificate.votes(&TestContext).collect();
    assert_eq!(reconstructed, expected);
}
