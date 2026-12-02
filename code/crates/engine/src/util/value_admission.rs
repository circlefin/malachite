//! Publishing what consensus would keep at the per-round cap.

use std::sync::Arc;

use derive_where::derive_where;
use tokio::sync::watch;

use malachitebft_core_consensus::ValueAdmission;
use malachitebft_core_types::Context;

/// The consensus actor's end of the published [`ValueAdmission`] snapshot.
///
/// Create one, hand [`reader`](Self::reader) to the application, and pass the publisher to the
/// consensus actor. Until the actor publishes, readers see a snapshot that admits every value.
pub struct ValueAdmissionPublisher<Ctx: Context> {
    tx: watch::Sender<Arc<ValueAdmission<Ctx>>>,
}

impl<Ctx: Context> ValueAdmissionPublisher<Ctx> {
    pub fn new() -> Self {
        let (tx, _) = watch::channel(Arc::new(ValueAdmission::default()));
        Self { tx }
    }

    /// A reader of the snapshots this publisher publishes.
    pub fn reader(&self) -> ValueAdmissionReader<Ctx> {
        ValueAdmissionReader {
            rx: self.tx.subscribe(),
        }
    }

    /// Replace the published snapshot with `admission`, unless it is unchanged.
    ///
    /// Returns whether the published snapshot changed.
    pub(crate) fn publish(&self, admission: ValueAdmission<Ctx>) -> bool {
        if **self.tx.borrow() == admission {
            return false;
        }

        self.tx.send_replace(Arc::new(admission));
        true
    }
}

impl<Ctx: Context> Default for ValueAdmissionPublisher<Ctx> {
    fn default() -> Self {
        Self::new()
    }
}

/// The application's end of the published [`ValueAdmission`] snapshot.
///
/// Reading returns an owned copy, so a reader never holds anything that could keep the
/// consensus actor from publishing.
#[derive_where(Clone)]
pub struct ValueAdmissionReader<Ctx: Context> {
    rx: watch::Receiver<Arc<ValueAdmission<Ctx>>>,
}

impl<Ctx: Context> ValueAdmissionReader<Ctx> {
    /// The latest published snapshot, as a copy to call [`ValueAdmission::admit`] on.
    pub fn snapshot(&self) -> ValueAdmission<Ctx> {
        // Hold the channel's lock only to copy the pointer, not the snapshot.
        let latest = Arc::clone(&self.rx.borrow());
        ValueAdmission::clone(&latest)
    }
}

#[cfg(test)]
mod tests {
    use malachitebft_core_consensus::{Params as ConsensusParams, State, ValuePayload};
    use malachitebft_core_types::Round;
    use malachitebft_test::utils::validators::make_validators;
    use malachitebft_test::{Height, TestContext, ValidatorSet, Value};

    use super::{ValueAdmission, ValueAdmissionPublisher};

    /// The snapshot of a running height 1 with no entries yet.
    fn snapshot_at_height_one() -> ValueAdmission<TestContext> {
        let validators: Vec<_> = make_validators([1, 1, 1])
            .into_iter()
            .map(|(validator, _)| validator)
            .collect();
        let state = State::new(
            TestContext::new(),
            Height::new(1),
            ValidatorSet::new(validators.clone()),
            ConsensusParams {
                address: validators[0].address,
                threshold_params: Default::default(),
                value_payload: ValuePayload::ProposalAndParts,
                enabled: true,
            },
            1000,
            1000,
        );
        state.value_admission()
    }

    #[test]
    fn a_reader_starts_with_a_snapshot_that_admits_every_value() {
        let publisher = ValueAdmissionPublisher::<TestContext>::new();

        assert_eq!(publisher.reader().snapshot(), ValueAdmission::default());
    }

    #[test]
    fn publish_replaces_the_snapshot_only_when_it_changes() {
        let publisher = ValueAdmissionPublisher::<TestContext>::new();
        let reader = publisher.reader();
        let snapshot = snapshot_at_height_one();

        assert!(publisher.publish(snapshot.clone()));
        assert_eq!(reader.snapshot(), snapshot);

        assert!(!publisher.publish(snapshot.clone()));
        assert_eq!(reader.snapshot(), snapshot);

        assert!(publisher.publish(ValueAdmission::default()));
        assert_eq!(reader.snapshot(), ValueAdmission::default());
    }

    #[test]
    fn admitting_on_a_snapshot_leaves_the_published_one_unchanged() {
        let publisher = ValueAdmissionPublisher::<TestContext>::new();
        let reader = publisher.reader();
        let snapshot = snapshot_at_height_one();
        publisher.publish(snapshot.clone());

        let mut copy = reader.snapshot();
        assert!(copy.admit(Height::new(1), Round::new(0), &Value::new(0).id()));
        assert_ne!(copy, snapshot);

        assert_eq!(reader.snapshot(), snapshot);
    }
}
