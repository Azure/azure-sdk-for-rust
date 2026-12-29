// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

use super::processor::ProcessorConsumersMap;
use crate::{
    error::{ErrorKind, Result},
    models::{Checkpoint, ConsumerClientDetails, EventHubPartitionProperties, ReceivedEventData},
    processor::CheckpointStore,
    EventHubsError, EventReceiver,
};
use azure_core::Uuid;
use futures::Stream;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock, Weak,
    },
};
use tracing::{debug, trace, warn};

/// Represents a client for interacting with a specific partition in Event Hubs.
///
/// Use this client to receive events, read partition properties, and update checkpoints.
///
/// When the partition is reassigned, the processor shuts down, or the broker
/// disconnects the receiver via epoch, [`stream_events()`](Self::stream_events)
/// yields [`ErrorKind::ConsumerDisconnected`]. Once the processor closes this
/// client, [`get_partition_properties()`](Self::get_partition_properties) and
/// [`update_checkpoint()`](Self::update_checkpoint) also return that error.
/// Reacquire a client via
/// [`EventProcessor::next_partition_client()`](crate::EventProcessor::next_partition_client).
pub struct PartitionClient {
    partition_id: String,
    client_id: Uuid,
    checkpoint_store: Arc<dyn CheckpointStore + Send + Sync>,
    client_details: ConsumerClientDetails,
    event_receiver: OnceLock<EventReceiver>,
    closed: AtomicBool,
    consumers: Weak<ProcessorConsumersMap>,
}

// It's safe to use the PartitionClient from multiple threads simultaneously.
unsafe impl Send for PartitionClient {}
unsafe impl Sync for PartitionClient {}

impl PartitionClient {
    pub(crate) fn new(
        partition_id: String,
        checkpoint_store: Arc<dyn CheckpointStore + Send + Sync>,
        client_details: ConsumerClientDetails,
        consumers: Weak<ProcessorConsumersMap>,
    ) -> Self {
        Self {
            partition_id,
            client_id: Uuid::new_v4(),
            checkpoint_store,
            client_details,
            event_receiver: OnceLock::new(),
            closed: AtomicBool::new(false),
            consumers,
        }
    }

    /// Returns the partition ID of the `PartitionClient`.
    ///
    /// # Returns
    /// A reference to the partition ID as a String slice.
    pub fn get_partition_id(&self) -> &str {
        &self.partition_id
    }

    /// Returns the current properties of this partition, including the sequence
    /// number and offset of the last enqueued event.
    ///
    /// You can read properties before calling [`stream_events()`](Self::stream_events).
    /// This operation doesn't receive events or advance the checkpoint.
    ///
    /// # Errors
    /// Returns [`ErrorKind::ConsumerDisconnected`] if the processor has already
    /// closed this client. Returns an error if the management request fails or
    /// the service returns an invalid response.
    ///
    /// # Examples
    /// ```no_run
    /// # use azure_messaging_eventhubs::{EventProcessor, Result};
    /// # async fn example(processor: &EventProcessor) -> Result<()> {
    /// let client = processor.next_partition_client().await?;
    /// let properties = client.get_partition_properties().await?;
    /// assert_eq!(properties.id, client.get_partition_id());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_partition_properties(&self) -> Result<EventHubPartitionProperties> {
        if self.is_closed() {
            return Err(ErrorKind::ConsumerDisconnected(None).into());
        }

        let receiver = self.event_receiver.get().ok_or_else(|| {
            EventHubsError::with_message(format!(
                "Event receiver is not set for partition {}.",
                self.partition_id
            ))
        })?;
        receiver
            .management_instance()
            .get_eventhub_partition_properties(
                &self.client_details.eventhub_name,
                &self.partition_id,
            )
            .await
    }

    /// Stops delivery immediately and returns best-effort receiver cleanup.
    /// Called by load-balancer reconciliation as a backstop for the
    /// broker-initiated disconnect path. Idempotent.
    pub(crate) fn request_close_receiver(&self) -> impl Future<Output = ()> + '_ {
        self.closed.store(true, Ordering::Release);
        let closing = self.event_receiver.get().map(EventReceiver::request_close);
        async move {
            if let Some(closing) = closing {
                if let Err(e) = closing.await {
                    warn!(
                        partition_id = %self.partition_id,
                        err = ?e,
                        "Failed to close event receiver during revocation for partition."
                    );
                }
            }
        }
    }

    pub(crate) fn client_id(&self) -> &Uuid {
        &self.client_id
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Receives events from the partition.
    ///
    /// This method returns a stream of `ReceivedEventData` wrapped in a `Result`.
    /// The stream yields events as they are received from the partition.
    ///
    /// The partition's attach starts when this stream is polled and the partition
    /// needs one, because a polled receiver can reuse an existing link. Polling can
    /// return `Pending` while the connection and the attach are still running.
    /// An unknown consumer group and an unknown partition id are reported here as
    /// stream errors, not from [`EventProcessor::run`](crate::EventProcessor::run).
    ///
    /// # Returns
    /// A stream of `Result<ReceivedEventData>` representing the received events.
    pub fn stream_events(&self) -> impl Stream<Item = Result<ReceivedEventData>> + '_ {
        if let Some(event_receiver) = self.event_receiver.get() {
            Box::pin(event_receiver.stream_events())
                as Pin<Box<dyn Stream<Item = Result<ReceivedEventData>> + '_>>
        } else {
            warn!(
                partition_id = %self.partition_id,
                "stream_events called but event receiver is not set for this partition; \
                 returning an error stream."
            );
            Box::pin(futures::stream::once(std::future::ready(Err(
                EventHubsError::with_message(format!(
                    "Event receiver is not set for partition {}.",
                    self.partition_id
                )),
            ))))
        }
    }

    /// Closes the `PartitionClient` by detaching the event receiver and removing the partition client
    /// from the processor's consumers map.
    ///
    /// This method performs the following steps:
    /// 1. Detaches the event receiver if it is set, ensuring no further events are received.
    /// 2. Attempts to remove the partition client from the processor's consumers map.
    ///    - If the consumers map has already been dropped, a warning is logged.
    ///
    /// # Errors
    /// Returns an error if detaching the event receiver fails or if removing the partition client
    /// from the consumers map encounters an issue.
    ///
    /// # Example
    /// ```
    /// # use azure_messaging_eventhubs::processor::PartitionClient;
    /// # async fn example(partition_client: PartitionClient) -> Result<(), Box<dyn std::error::Error>> {
    /// partition_client.close().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn close(mut self) -> Result<()> {
        // Detach the event receiver
        if let Some(event_receiver) = self.event_receiver.take() {
            debug!(partition_id = %self.partition_id, "Closing event receiver for partition.");
            event_receiver.close().await?;
        } else {
            debug!(partition_id = %self.partition_id, "Event receiver not set for partition.");
        }
        // Remove the partition client from the processor.
        let consumers = self.consumers.upgrade();
        if let Some(consumers) = consumers {
            debug!(
                partition_id = %self.partition_id,
                "Removing client for partition from the consumers map."
            );
            consumers.remove_partition_client(&self)?;
        }
        Ok(())
    }

    /// Updates the checkpoint for the current partition.
    ///
    /// This method reads the offset and the sequence number from the provided [`ReceivedEventData`]
    /// and updates the checkpoint in the [`CheckpointStore`].
    ///
    /// Shutdown and partition reassignment do not wait for or cancel checkpoint updates already
    /// in progress. Such updates can complete after ownership is released and overwrite a newer
    /// owner's checkpoint. Finish checkpoint updates before calling
    /// [`EventProcessor::shutdown()`](crate::EventProcessor::shutdown).
    ///
    /// # Arguments
    /// * `event_data` - The event data that carries the offset and the sequence number to record.
    ///
    /// # Errors
    /// Returns [`ErrorKind::ConsumerDisconnected`] without writing to the store if the processor
    /// has already closed this client for shutdown or partition reassignment.
    ///
    /// Returns [`ErrorKind::MissingCheckpointMetadata`](crate::error::ErrorKind::MissingCheckpointMetadata)
    /// when the event carries no offset and no sequence number. Such an event names no position in
    /// the partition, and a checkpoint with both fields empty erases the position the store holds.
    /// Returns an error also when the checkpoint store fails to write the checkpoint.
    pub async fn update_checkpoint(&self, event_data: &ReceivedEventData) -> Result<()> {
        if self.is_closed() {
            return Err(ErrorKind::ConsumerDisconnected(None).into());
        }

        let offset = event_data.offset().clone();
        let sequence_number = event_data.sequence_number();
        if offset.is_none() && sequence_number.is_none() {
            return Err(EventHubsError::from(ErrorKind::MissingCheckpointMetadata {
                partition_id: self.partition_id.clone(),
            }));
        }

        debug!(
            partition_id = %self.partition_id,
            sequence_number = ?sequence_number,
            offset = ?offset,
            "Updating checkpoint for partition."
        );
        let checkpoint = Checkpoint {
            fully_qualified_namespace: self.client_details.fully_qualified_namespace.clone(),
            event_hub_name: self.client_details.eventhub_name.clone(),
            consumer_group: self.client_details.consumer_group.clone(),
            partition_id: self.partition_id.clone(),
            offset,
            sequence_number,
        };
        self.checkpoint_store
            .update_checkpoint(checkpoint)
            .await
            .map_err(|e| {
                e.with_context(format!(
                    "Failed to update checkpoint for partition {}",
                    self.partition_id
                ))
                .into()
            })
    }

    pub(crate) fn set_event_receiver(&self, event_receiver: EventReceiver) -> Result<()> {
        // Set the event receiver
        self.event_receiver.set(event_receiver).map_err(|_| {
            warn!(
                partition_id = %self.partition_id,
                "Event receiver already set for partition."
            );
            // If the event receiver is already set, return an error
            EventHubsError::with_message(format!(
                "Event receiver already set for partition {}",
                self.partition_id
            ))
        })?;
        Ok(())
    }
}

impl Drop for PartitionClient {
    fn drop(&mut self) {
        trace!(
            partition_id = %self.partition_id,
            "Dropping PartitionClient for partition."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Checkpoint, CheckpointStore, ConsumerClientDetails, PartitionClient, ReceivedEventData,
    };
    use crate::{
        error::ErrorKind, event_processor::Ownership,
        in_memory_checkpoint_store::InMemoryCheckpointStore, ConsumerClient,
    };
    // Every AMQP name this module needs is declared here, not inherited from
    // the parent module, so the tests survive a change to the parent imports.
    use azure_core::http::StatusCode;
    use azure_core_amqp::{
        error::AmqpErrorKind, message::AmqpAnnotations, AmqpError, AmqpMessage, AmqpSymbol,
        AmqpValue,
    };
    use azure_core_test::credentials::MockCredential;
    use futures::poll;
    use std::sync::{Arc, Weak};
    use tokio::sync::Notify;

    const TEST_NAMESPACE: &str = "ns.servicebus.windows.net";
    const TEST_EVENT_HUB: &str = "test-eventhub";
    const TEST_CONSUMER_GROUP: &str = "test-consumer-group";

    fn client_details() -> ConsumerClientDetails {
        ConsumerClientDetails {
            fully_qualified_namespace: TEST_NAMESPACE.to_string(),
            consumer_group: TEST_CONSUMER_GROUP.to_string(),
            eventhub_name: TEST_EVENT_HUB.to_string(),
            client_id: "test-client".to_string(),
        }
    }

    fn client_with_store(partition_id: &str) -> (PartitionClient, Arc<InMemoryCheckpointStore>) {
        let store = Arc::new(InMemoryCheckpointStore::new());
        let client = PartitionClient::new(
            partition_id.to_string(),
            store.clone(),
            client_details(),
            Weak::new(),
        );
        (client, store)
    }

    /// Builds an event whose AMQP message carries message annotations. An
    /// empty slice still sets an empty annotation map, which is not the same
    /// input as an absent map.
    fn event_with(pairs: &[(&str, AmqpValue)]) -> ReceivedEventData {
        let mut annotations = AmqpAnnotations::new();
        for (key, value) in pairs {
            annotations.insert(AmqpSymbol::from(*key), value.clone());
        }
        AmqpMessage::builder()
            .with_message_annotations(annotations)
            .build()
            .into()
    }

    fn event_without_annotations() -> ReceivedEventData {
        AmqpMessage::default().into()
    }

    struct FailingCheckpointStore;

    #[async_trait::async_trait]
    impl CheckpointStore for FailingCheckpointStore {
        async fn claim_ownership(
            &self,
            _ownerships: &[Ownership],
        ) -> azure_core::Result<Vec<Ownership>> {
            unreachable!("update_checkpoint must not claim ownership")
        }

        async fn list_checkpoints(
            &self,
            _namespace: &str,
            _event_hub_name: &str,
            _consumer_group: &str,
        ) -> azure_core::Result<Vec<Checkpoint>> {
            unreachable!("update_checkpoint must not list checkpoints")
        }

        async fn list_ownerships(
            &self,
            _namespace: &str,
            _event_hub_name: &str,
            _consumer_group: &str,
        ) -> azure_core::Result<Vec<Ownership>> {
            unreachable!("update_checkpoint must not list ownerships")
        }

        async fn update_checkpoint(&self, _checkpoint: Checkpoint) -> azure_core::Result<()> {
            Err(azure_core::Error::with_message(
                azure_core::error::ErrorKind::Other,
                "store is down",
            ))
        }
    }

    struct BlockingCheckpointStore {
        inner: InMemoryCheckpointStore,
        resume_write: Notify,
    }

    #[async_trait::async_trait]
    impl CheckpointStore for BlockingCheckpointStore {
        async fn claim_ownership(
            &self,
            _ownerships: &[Ownership],
        ) -> azure_core::Result<Vec<Ownership>> {
            unreachable!("update_checkpoint must not claim ownership")
        }

        async fn list_checkpoints(
            &self,
            namespace: &str,
            event_hub_name: &str,
            consumer_group: &str,
        ) -> azure_core::Result<Vec<Checkpoint>> {
            self.inner
                .list_checkpoints(namespace, event_hub_name, consumer_group)
                .await
        }

        async fn list_ownerships(
            &self,
            _namespace: &str,
            _event_hub_name: &str,
            _consumer_group: &str,
        ) -> azure_core::Result<Vec<Ownership>> {
            unreachable!("update_checkpoint must not list ownerships")
        }

        async fn update_checkpoint(&self, checkpoint: Checkpoint) -> azure_core::Result<()> {
            if checkpoint.sequence_number == Some(17) {
                self.resume_write.notified().await;
            }
            self.inner.update_checkpoint(checkpoint).await
        }
    }

    async fn client_with_receiver(partition_id: &str) -> (PartitionClient, ConsumerClient) {
        let consumer = ConsumerClient::new_unconnected(
            TEST_NAMESPACE,
            TEST_EVENT_HUB,
            Arc::new(MockCredential),
        )
        .unwrap();
        let (client, _) = client_with_store(partition_id);
        let receiver = consumer
            .open_receiver_on_partition(partition_id.to_string(), None)
            .await
            .unwrap();
        client.set_event_receiver(receiver).unwrap();
        (client, consumer)
    }

    #[tokio::test]
    async fn get_partition_properties_uses_the_consumer_connection_before_streaming() {
        let (client, consumer) = client_with_receiver("3").await;
        consumer
            .force_error(AmqpError::new_management_error(StatusCode::NotFound, None))
            .unwrap();

        let error = client.get_partition_properties().await.unwrap_err();
        assert!(matches!(
            error.kind,
            ErrorKind::AmqpError(e)
                if matches!(e.kind(), AmqpErrorKind::ManagementStatusCode(StatusCode::NotFound, _))
        ));
    }

    #[tokio::test]
    async fn get_partition_properties_rejects_a_closed_client() {
        let (client, consumer) = client_with_receiver("3").await;
        consumer
            .force_error(AmqpError::with_message("offline"))
            .unwrap();
        let closing = client.request_close_receiver();
        let error = client.get_partition_properties().await.unwrap_err();
        assert!(matches!(error.kind, ErrorKind::ConsumerDisconnected(None)));
        assert!(consumer
            .recoverable_connection()
            .get_forced_error()
            .is_err());
        closing.await;
    }

    #[tokio::test]
    async fn update_checkpoint_rejects_a_closed_client_and_preserves_newer_progress() {
        let (client, store) = client_with_store("0");
        let client = Arc::new(client);
        let retained_client = Arc::clone(&client);
        let next_client = PartitionClient::new(
            "0".to_string(),
            store.clone(),
            client_details(),
            Weak::new(),
        );
        let old_event = event_with(&[("x-opt-sequence-number", AmqpValue::Long(17))]);
        let new_event = event_with(&[("x-opt-sequence-number", AmqpValue::Long(99))]);

        // Closure must reject writes immediately, even before receiver cleanup is polled.
        let closing = client.request_close_receiver();
        next_client.update_checkpoint(&new_event).await.unwrap();
        let error = retained_client
            .update_checkpoint(&old_event)
            .await
            .expect_err("a retained closed client must reject checkpoint updates");
        assert!(matches!(error.kind, ErrorKind::ConsumerDisconnected(None)));

        let stored = store
            .list_checkpoints(TEST_NAMESPACE, TEST_EVENT_HUB, TEST_CONSUMER_GROUP)
            .await
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].sequence_number, Some(99));
        closing.await;
    }

    #[tokio::test]
    async fn update_checkpoint_already_in_progress_can_complete_after_closure() {
        let store = Arc::new(BlockingCheckpointStore {
            inner: InMemoryCheckpointStore::new(),
            resume_write: Notify::new(),
        });
        let client = PartitionClient::new(
            "0".to_string(),
            store.clone(),
            client_details(),
            Weak::new(),
        );
        let next_client = PartitionClient::new(
            "0".to_string(),
            store.clone(),
            client_details(),
            Weak::new(),
        );
        let old_event = event_with(&[("x-opt-sequence-number", AmqpValue::Long(17))]);
        let new_event = event_with(&[("x-opt-sequence-number", AmqpValue::Long(99))]);
        let mut pending_write = std::pin::pin!(client.update_checkpoint(&old_event));
        assert!(poll!(pending_write.as_mut()).is_pending());

        // The store has accepted this write. Closing the client cannot cancel it.
        let mut closing = std::pin::pin!(client.request_close_receiver());
        assert!(poll!(closing.as_mut()).is_ready());
        next_client.update_checkpoint(&new_event).await.unwrap();
        store.resume_write.notify_one();
        pending_write.await.unwrap();

        let stored = store
            .list_checkpoints(TEST_NAMESPACE, TEST_EVENT_HUB, TEST_CONSUMER_GROUP)
            .await
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].sequence_number, Some(17));
    }

    #[tokio::test]
    async fn update_checkpoint_rejects_an_event_without_message_annotations() {
        let (client, store) = client_with_store("0");
        let event = event_without_annotations();

        let result = client.update_checkpoint(&event).await;
        let stored = store
            .list_checkpoints(TEST_NAMESPACE, TEST_EVENT_HUB, TEST_CONSUMER_GROUP)
            .await
            .expect("the store must list its checkpoints");

        assert!(
            stored.is_empty(),
            "an event without message annotations must write no checkpoint, got: {stored:?}"
        );
        assert!(
            result.is_err(),
            "an event without message annotations must return an error to the caller"
        );
    }

    #[tokio::test]
    async fn update_checkpoint_rejects_an_event_without_offset_or_sequence_number() {
        let (client, store) = client_with_store("1");
        let event = event_with(&[("x-opt-partition-key", AmqpValue::String("pk".into()))]);

        let result = client.update_checkpoint(&event).await;
        let stored = store
            .list_checkpoints(TEST_NAMESPACE, TEST_EVENT_HUB, TEST_CONSUMER_GROUP)
            .await
            .expect("the store must list its checkpoints");

        assert!(
            stored.is_empty(),
            "annotations without an offset and without a sequence number must write no \
             checkpoint, got: {stored:?}"
        );
        assert!(
            result.is_err(),
            "annotations without an offset and without a sequence number must return an error"
        );
    }

    #[tokio::test]
    async fn update_checkpoint_rejects_annotations_with_the_wrong_value_types() {
        let (client, store) = client_with_store("2");
        let event = event_with(&[
            ("x-opt-offset", AmqpValue::Long(42)),
            ("x-opt-sequence-number", AmqpValue::String("17".to_string())),
        ]);

        let result = client.update_checkpoint(&event).await;
        let stored = store
            .list_checkpoints(TEST_NAMESPACE, TEST_EVENT_HUB, TEST_CONSUMER_GROUP)
            .await
            .expect("the store must list its checkpoints");

        assert!(
            stored.is_empty(),
            "annotations with the wrong value types must write no checkpoint, got: {stored:?}"
        );
        assert!(
            result.is_err(),
            "annotations with the wrong value types must return an error"
        );
    }

    #[tokio::test]
    async fn update_checkpoint_error_names_the_partition_and_the_kind() {
        let (client, _store) = client_with_store("7");
        let event = event_with(&[]);

        let error = client
            .update_checkpoint(&event)
            .await
            .expect_err("an event without the two annotations must return an error");

        let ErrorKind::MissingCheckpointMetadata { partition_id } = &error.kind else {
            panic!("the caller must be able to match on the kind, got: {error:?}");
        };
        assert_eq!(
            partition_id.as_str(),
            "7",
            "the error must name the partition, got: {partition_id}"
        );
    }

    #[tokio::test]
    async fn update_checkpoint_writes_an_offset_only_checkpoint() {
        let (client, store) = client_with_store("3");
        let event = event_with(&[("x-opt-offset", AmqpValue::String("1024".to_string()))]);

        client
            .update_checkpoint(&event)
            .await
            .expect("an offset alone must write a checkpoint");

        let stored = store
            .list_checkpoints(TEST_NAMESPACE, TEST_EVENT_HUB, TEST_CONSUMER_GROUP)
            .await
            .expect("the store must list its checkpoints");
        assert_eq!(stored.len(), 1, "the store must hold one checkpoint");
        assert_eq!(stored[0].offset, Some("1024".to_string()));
        assert_eq!(stored[0].sequence_number, None);
    }

    #[tokio::test]
    async fn update_checkpoint_writes_a_sequence_number_only_checkpoint() {
        let (client, store) = client_with_store("4");
        let event = event_with(&[("x-opt-sequence-number", AmqpValue::Long(17))]);

        client
            .update_checkpoint(&event)
            .await
            .expect("a sequence number alone must write a checkpoint");

        let stored = store
            .list_checkpoints(TEST_NAMESPACE, TEST_EVENT_HUB, TEST_CONSUMER_GROUP)
            .await
            .expect("the store must list its checkpoints");
        assert_eq!(stored.len(), 1, "the store must hold one checkpoint");
        assert_eq!(stored[0].offset, None);
        assert_eq!(stored[0].sequence_number, Some(17));
    }

    #[tokio::test]
    async fn update_checkpoint_writes_both_values_and_the_identity_fields() {
        let (client, store) = client_with_store("5");
        let event = event_with(&[
            ("x-opt-offset", AmqpValue::String("2048".to_string())),
            ("x-opt-sequence-number", AmqpValue::Long(99)),
        ]);

        client
            .update_checkpoint(&event)
            .await
            .expect("a complete pair of annotations must write a checkpoint");

        let stored = store
            .list_checkpoints(TEST_NAMESPACE, TEST_EVENT_HUB, TEST_CONSUMER_GROUP)
            .await
            .expect("the store must list its checkpoints");
        assert_eq!(stored.len(), 1, "the store must hold one checkpoint");
        assert_eq!(stored[0].fully_qualified_namespace, TEST_NAMESPACE);
        assert_eq!(stored[0].event_hub_name, TEST_EVENT_HUB);
        assert_eq!(stored[0].consumer_group, TEST_CONSUMER_GROUP);
        assert_eq!(stored[0].partition_id, "5");
        assert_eq!(stored[0].offset, Some("2048".to_string()));
        assert_eq!(stored[0].sequence_number, Some(99));
    }

    #[tokio::test]
    async fn update_checkpoint_reports_a_store_failure_with_its_context() {
        let client = PartitionClient::new(
            "6".to_string(),
            Arc::new(FailingCheckpointStore),
            client_details(),
            Weak::new(),
        );
        let event = event_with(&[
            ("x-opt-offset", AmqpValue::String("4096".to_string())),
            ("x-opt-sequence-number", AmqpValue::Long(5)),
        ]);

        let error = client
            .update_checkpoint(&event)
            .await
            .expect_err("a store failure must reach the caller");

        assert!(
            matches!(error.kind, ErrorKind::AzureCore(_)),
            "a store failure must keep the Azure Core kind, got: {error:?}"
        );
        assert!(
            error
                .to_string()
                .contains("Failed to update checkpoint for partition 6"),
            "the error must name the partition, got: {error}"
        );
    }
}
