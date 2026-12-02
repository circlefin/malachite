use derive_where::derive_where;

use malachitebft_core_types::*;

use crate::types::{LivenessMsg, MisbehaviorEvidence, SignedConsensusMsg};
use crate::{ConsensusMsg, Error, Input, PeerId, Role, ValueAdmission, VoteExtensionError};

/// Provides a way to construct the appropriate [`Resume`] value to
/// resume execution after handling an [`Effect`].
///
/// Each `Effect` embeds a value that implements [`Resumable`]
/// which is used to construct the appropriate [`Resume`] value.
///
/// ## Example
///
/// ```rust,ignore
/// fn effect_handler(effect: Effect<Ctx>) -> Result<Resume<Ctx>, Error> {
///     match effect {
///         Effect::ScheduleTimeout(timeout, r) => {
///             schedule_timeout(timeout);
///             Ok(r.resume_with(()))
///         }
///         Effect::GetValue(height, round, timeout, r) => {
///             request_value(height, round);
///             Ok(r.resume_with(()))
///         }
///        // ...
///     }
/// }
/// ```
pub trait Resumable<Ctx: Context> {
    /// The value type that will be used to resume execution
    type Value;

    /// Creates the appropriate [`Resume`] value to resume execution with.
    fn resume_with(self, value: Self::Value) -> Resume<Ctx>;
}

/// An effect which may be yielded by a consensus process.
///
/// Effects are handled by the caller using [`process!`][process]
/// and the consensus process is then resumed with an appropriate [`Resume`] value, as per
/// the documentation for each effect.
///
/// [process]: crate::process
#[must_use]
#[derive_where(Debug)]
pub enum Effect<Ctx>
where
    Ctx: Context,
{
    /// Cancel all outstanding timeouts
    ///
    /// Resume with: [`resume::Continue`]
    CancelAllTimeouts(resume::Continue),

    /// Cancel a given timeout
    ///
    /// Resume with: [`resume::Continue`]
    CancelTimeout(Timeout, resume::Continue),

    /// Schedule a timeout
    ///
    /// Resume with: [`resume::Continue`]
    ScheduleTimeout(Timeout, resume::Continue),

    /// Consensus is starting a new round with the given proposer, and a snapshot of what it
    /// would keep at the per-round cap
    ///
    /// Resume with: [`resume::Continue`]
    StartRound(
        Ctx::Height,
        Round,
        Ctx::Address,
        Role,
        ValueAdmission<Ctx>,
        resume::Continue,
    ),

    /// Publish a message to peers
    ///
    /// Resume with: [`resume::Continue`]
    PublishConsensusMsg(SignedConsensusMsg<Ctx>, resume::Continue),

    /// Publish a liveness message to peers
    ///
    /// Resume with: [`resume::Continue`]
    PublishLivenessMsg(LivenessMsg<Ctx>, resume::Continue),

    /// Re-publish a vote to peers
    ///
    /// Resume with: [`resume::Continue`]
    RepublishVote(SignedVote<Ctx>, resume::Continue),

    /// Re-publish a round certificate to peers
    ///
    /// Resume with: [`resume::Continue`]
    RepublishRoundCertificate(RoundCertificate<Ctx>, resume::Continue),

    /// Requests the application to build a value for consensus to run on.
    ///
    /// Because this operation may be asynchronous, this effect does not expect a resumption
    /// with a value, rather the application is expected to propose a value within the timeout duration.
    ///
    /// The application MUST eventually feed a [`Propose`][crate::input::Input::Propose]
    /// input to consensus within the specified timeout duration.
    ///
    /// Resume with: [`resume::Continue`]
    GetValue(Ctx::Height, Round, Timeout, resume::Continue),

    /// Requests the application to re-stream a proposal that it has already seen.
    ///
    /// The application MUST re-publish again to its peers all
    /// the proposal parts pertaining to that value.
    ///
    /// Resume with: [`resume::Continue`]
    RestreamProposal(
        /// Height of the value
        Ctx::Height,
        /// Round of the value
        Round,
        /// Valid round of the value
        Round,
        /// Address of the proposer for that value
        Ctx::Address,
        /// Value ID of the value to restream
        ValueId<Ctx>,
        /// For resumption
        resume::Continue,
    ),

    /// The commit certificate for a synced value response verified: hand the
    /// raw value bytes to the host for decoding/validation.
    ///
    /// "verified" refers to the certificate gate, not the value's validity —
    /// the host's verdict (Valid or Invalid) is determined afterwards.
    ///
    /// Resume with: [`resume::Continue`]
    CertVerifiedSyncValue(
        /// The value response
        ValueResponse<Ctx>,
        /// The proposer for that value
        Ctx::Address,
        /// How to resume
        resume::Continue,
    ),

    /// Processing the commit certificate for a synced value response failed
    /// (verification rejected it, or a downstream error occurred while applying
    /// it); the engine decides whether to blame the peer or treat it as local.
    ///
    /// Resume with: [`resume::Continue`]
    CertRejectedSyncValue(
        /// The peer that sent the response
        PeerId,
        /// The height for which the response was sent
        Ctx::Height,
        /// The error that was encountered
        Error<Ctx>,
        /// How to resume
        resume::Continue,
    ),

    /// Notifies the application that consensus has decided on a value.
    ///
    /// This message includes a commit certificate containing the ID of
    /// the value that was decided on, the height and round at which it was decided,
    /// and the aggregated signatures of the validators that committed to it.
    ///
    /// The accompanying [`VoteExtensions`] are those attached to the vote keeper's
    /// precommits for the decided value **at emit time**. Under
    /// `VoteExtensionPolicy::Required`, that set matches the committers: extensionless
    /// precommits rebuilt from a round certificate are never stored. Late gossip during
    /// a finalization window may enlarge the set on [`Effect::Finalize`]; Sync, no
    /// `target_time`, and an already-overrun window keep this Decide-time snapshot.
    ///
    /// The application is expected to commit the decision, but advancing to the
    /// next height happens later, in response to the [`Effect::Finalize`] effect.
    ///
    /// Resume with: [`resume::Continue`]
    Decide(
        CommitCertificate<Ctx>,
        VoteExtensions<Ctx>,
        resume::Continue,
    ),

    /// Sign a vote with this node's private key
    ///
    /// The signer may decline to sign — see [`resume::SignedVote`].
    ///
    /// Resume with: [`resume::SignedVote`]
    SignVote(Ctx::Vote, resume::SignedVote),

    /// Sign a proposal with this node's private key
    ///
    /// The signer may decline to sign — see [`resume::SignedProposal`].
    ///
    /// Resume with: [`resume::SignedProposal`]
    SignProposal(Ctx::Proposal, resume::SignedProposal),

    /// Verify a signature
    ///
    /// Resume with: [`resume::SignatureValidity`]
    VerifySignature(
        SignedMessage<Ctx, ConsensusMsg<Ctx>>,
        PublicKey<Ctx>,
        resume::SignatureValidity,
    ),

    /// Verify a commit certificate
    ///
    /// Resume with: [`resume::CertificateValidity`]
    VerifyCommitCertificate(
        CommitCertificate<Ctx>,
        Ctx::ValidatorSet,
        ThresholdParams,
        resume::CertificateValidity,
    ),

    /// Verify an extended commit certificate.
    ///
    /// Validates both per-validator precommit signatures and any attached
    /// vote-extension signatures against their scope, plus the 2/3+ quorum.
    /// Used on the sync receive path so that an extension cannot be forged
    /// onto a sync-arrived certificate.
    ///
    /// The handler MUST also ask the application to verify the contents of
    /// every attached vote extension, as it does for a live precommit, and
    /// report a refusal as [`CertificateError::InvalidVoteExtension`].
    /// Signatures alone do not establish that the extensions say anything the
    /// application accepts, and the certified height is decided on the strength
    /// of this answer.
    ///
    /// Resume with: [`resume::CertificateValidity`]
    VerifyExtendedCommitCertificate(
        ExtendedCommitCertificate<Ctx>,
        Ctx::ValidatorSet,
        ThresholdParams,
        VoteExtensionPolicy,
        resume::CertificateValidity,
    ),

    /// Verify a polka certificate
    ///
    /// Resume with: [`resume::CertificateValidity`]
    VerifyPolkaCertificate(
        PolkaCertificate<Ctx>,
        Ctx::ValidatorSet,
        ThresholdParams,
        resume::CertificateValidity,
    ),

    /// Verify a round certificate
    ///
    /// Resume with: [`resume::CertificateValidity`]
    VerifyRoundCertificate(
        RoundCertificate<Ctx>,
        Ctx::ValidatorSet,
        ThresholdParams,
        resume::CertificateValidity,
    ),

    /// Append an entry to the Write-Ahead Log for crash recovery.
    ///
    /// The entry carries a consensus [`Input`]; only a subset of variants is persisted by the
    /// WAL codec — variants that must not be persisted are rejected at the codec layer with an
    /// I/O error. If the WAL is not at the given height, the entry is ignored.
    ///
    /// Resume with: [`resume::Continue`]`
    WalAppend(Ctx::Height, Input<Ctx>, resume::Continue),

    /// Allows the application to extend the pre-commit vote with arbitrary data.
    ///
    /// When consensus is preparing to send a pre-commit vote, it first calls `ExtendVote`.
    /// The application then returns a blob of data called a vote extension.
    /// This data is opaque to the consensus algorithm but can contain application-specific information.
    /// The proposer of the next block will receive all vote extensions along with the commit certificate.
    ///
    /// Only emitted if vote extensions are enabled.
    ///
    /// A host that replays the write-ahead log through the ordinary input path
    /// must first call
    /// [`State::record_recovered_own_precommit_extensions`][crate::State::record_recovered_own_precommit_extensions]
    /// so this effect is not emitted for a precommit this node already signed
    /// and logged. Resume with that stored extension if you handle replay
    /// yourself; a second application callout can diverge from what peers
    /// already recorded.
    ExtendVote(
        Ctx::Height,
        Round,
        ValueId<Ctx>,
        VoteExtensionPolicy,
        resume::VoteExtension,
    ),

    /// Verify a vote extension
    ///
    /// If the vote extension is deemed invalid, the vote it was part of
    /// will be discarded altogether. Extensions on a synced commit certificate
    /// are not emitted here; they are checked by the handler of
    /// [`Effect::VerifyExtendedCommitCertificate`], which holds all of them at
    /// once.
    ///
    /// The validator address identifies the validator that cast the precommit;
    /// it is part of the cryptographic scope bound into the extension signature
    /// so an extension cannot be replayed across validators.
    ///
    /// Only emitted if vote extensions are enabled.
    ///
    /// Resume with: [`resume::VoteExtensionValidity`]
    VerifyVoteExtension(
        Ctx::Height,
        Round,
        ValueId<Ctx>,
        Ctx::Address,
        SignedExtension<Ctx>,
        PublicKey<Ctx>,
        resume::VoteExtensionValidity,
    ),

    /// Notifies the application that a height has been finalized.
    ///
    /// Emitted after the finalization period for the height has elapsed (or immediately,
    /// when no `target_time` was configured for the height). The certificate carries any
    /// additional precommits collected during the finalization period, and the effect also
    /// carries the misbehavior evidence accumulated since [`Effect::Decide`] was emitted.
    ///
    /// The accompanying [`VoteExtensions`] are rebuilt from the vote keeper at finalize
    /// time. Late gossip precommits that upgrade an earlier extensionless store (or that
    /// arrive for the first time) can enlarge this set relative to [`Effect::Decide`].
    ///
    /// In response, the application must feed
    /// [`Input::StartHeight`][crate::input::Input::StartHeight] for the next height once it
    /// has committed the decided value. If it cannot commit the value, it should halt.
    ///
    /// Resume with: [`resume::Continue`]
    Finalize(
        CommitCertificate<Ctx>,
        VoteExtensions<Ctx>,
        MisbehaviorEvidence<Ctx>,
        resume::Continue,
    ),
}

/// A value with which the consensus process can be resumed after yielding an [`Effect`].
#[must_use]
#[allow(clippy::manual_non_exhaustive)]
#[derive_where(Debug)]
pub enum Resume<Ctx>
where
    Ctx: Context,
{
    /// Internal effect to start the coroutine.
    #[doc(hidden)]
    Start,

    /// Resume execution
    Continue,

    /// Resume execution with `Some(Ctx::ValidatorSet)` if a validator set
    /// was successfully fetched, or `None` otherwise.
    ValidatorSet(Option<Ctx::ValidatorSet>),

    /// Resume execution with the validity of the signature
    SignatureValidity(bool),

    /// Resume execution with the signed vote, or with `None` if the signer refused to sign it.
    ///
    /// A refusal is a definite answer from a healthy signer: consensus should not fail.
    SignedVote(Option<SignedMessage<Ctx, Ctx::Vote>>),

    /// Resume execution with the signed proposal, or `None` if the signer refused to sign it.
    ///
    /// A refusal is a definite answer from a healthy signer: consensus should not fail.
    SignedProposal(Option<SignedMessage<Ctx, Ctx::Proposal>>),

    /// Resume with an optional vote extension.
    /// See the [`Effect::ExtendVote`] effect for more information.
    VoteExtension(Option<SignedExtension<Ctx>>),

    /// Resume execution with the result of the verification of the [`SignedExtension`]
    VoteExtensionValidity(Result<(), VoteExtensionError>),

    /// Resume execution with the result of the verification of the [`CommitCertificate`]
    CertificateValidity(Result<(), CertificateError<Ctx>>),
}

pub mod resume {
    use crate::VoteExtensionError;

    use super::*;

    #[derive(Debug, Default)]
    pub struct Continue;

    impl<Ctx: Context> Resumable<Ctx> for Continue {
        type Value = ();

        fn resume_with(self, _: ()) -> Resume<Ctx> {
            Resume::Continue
        }
    }

    #[derive(Debug, Default)]
    pub struct SignatureValidity;

    impl<Ctx: Context> Resumable<Ctx> for SignatureValidity {
        type Value = bool;

        fn resume_with(self, value: Self::Value) -> Resume<Ctx> {
            Resume::SignatureValidity(value)
        }
    }

    #[derive(Debug, Default)]
    pub struct SignedVote;

    impl<Ctx: Context> Resumable<Ctx> for SignedVote {
        /// `None` means the vote is not signed: the signer declined the request, or could not
        /// answer it. Consensus abstains either way.
        type Value = Option<SignedMessage<Ctx, Ctx::Vote>>;

        fn resume_with(self, value: Self::Value) -> Resume<Ctx> {
            Resume::SignedVote(value)
        }
    }

    #[derive(Debug, Default)]
    pub struct SignedProposal;

    impl<Ctx: Context> Resumable<Ctx> for SignedProposal {
        /// `None` means the proposal is not signed, as on [`SignedVote`].
        type Value = Option<SignedMessage<Ctx, Ctx::Proposal>>;

        fn resume_with(self, a: Self::Value) -> Resume<Ctx> {
            Resume::SignedProposal(a)
        }
    }

    #[derive(Debug, Default)]
    pub struct VoteExtension;

    impl<Ctx: Context> Resumable<Ctx> for VoteExtension {
        type Value = Option<SignedExtension<Ctx>>;

        fn resume_with(self, value: Self::Value) -> Resume<Ctx> {
            Resume::VoteExtension(value)
        }
    }

    #[derive(Debug, Default)]
    pub struct CertificateValidity;

    impl<Ctx: Context> Resumable<Ctx> for CertificateValidity {
        type Value = Result<(), CertificateError<Ctx>>;

        fn resume_with(self, value: Self::Value) -> Resume<Ctx> {
            Resume::CertificateValidity(value)
        }
    }

    #[derive(Debug, Default)]
    pub struct VoteExtensionValidity;

    impl<Ctx: Context> Resumable<Ctx> for VoteExtensionValidity {
        type Value = Result<(), VoteExtensionError>;

        fn resume_with(self, value: Self::Value) -> Resume<Ctx> {
            Resume::VoteExtensionValidity(value)
        }
    }
}
