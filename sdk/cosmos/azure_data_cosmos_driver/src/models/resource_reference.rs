// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Resource reference types for Cosmos DB resources.
//!
//! These types provide compile-time safe references to Cosmos DB resources.
//! Each reference enforces either all-names or all-RIDs addressing through
//! internal enums, preventing mixed addressing modes.

use crate::models::{
    resource_id::{ResourceId, ResourceIdentifier, ResourceName},
    AccountEndpoint, AccountReference, PartitionKey, PartitionKeyDefinition, VectorEmbeddingPolicy,
};

use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
// =============================================================================
// DatabaseReference
// =============================================================================

/// A reference to a Cosmos DB database.
///
/// Contains either the name or resource identifier (RID) of the database,
/// along with a reference to its parent account. The addressing mode (name vs RID)
/// is enforced at compile time through internal enums.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct DatabaseReference(Arc<DatabaseReferenceInner>);

/// Shared state behind [`DatabaseReference`].
#[derive(Debug, PartialEq, Eq, Hash)]
struct DatabaseReferenceInner {
    /// Reference to the parent account.
    account: AccountReference,
    /// The database identifier (by name or by RID).
    id: ResourceIdentifier,
}

impl DatabaseReference {
    /// Creates a new database reference by name.
    pub fn from_name(account: AccountReference, name: impl Into<Cow<'static, str>>) -> Self {
        Self(Arc::new(DatabaseReferenceInner {
            account,
            id: ResourceIdentifier::ByName(ResourceName::new(name)),
        }))
    }

    /// Creates a new database reference by RID.
    pub fn from_rid(account: AccountReference, rid: impl Into<Cow<'static, str>>) -> Self {
        Self(Arc::new(DatabaseReferenceInner {
            account,
            id: ResourceIdentifier::ByRid(ResourceId::new(rid)),
        }))
    }

    /// Returns a reference to the parent account.
    pub fn account(&self) -> &AccountReference {
        &self.0.account
    }

    /// Returns the database name, if this is a name-based reference.
    pub fn name(&self) -> Option<&str> {
        self.0.id.name()
    }

    /// Returns the database RID, if this is a RID-based reference.
    pub fn rid(&self) -> Option<&str> {
        self.0.id.rid()
    }

    /// Returns `true` if this is a name-based reference.
    pub fn is_by_name(&self) -> bool {
        matches!(self.0.id, ResourceIdentifier::ByName(_))
    }

    /// Returns `true` if this is a RID-based reference.
    pub fn is_by_rid(&self) -> bool {
        matches!(self.0.id, ResourceIdentifier::ByRid(_))
    }

    /// Returns the name-based relative path: `/dbs/{name}`
    ///
    /// Returns `None` if this is a RID-based reference.
    pub fn name_based_path(&self) -> Option<String> {
        self.0.id.name().map(|n| format!("/dbs/{}", n))
    }

    /// Returns the RID-based relative path: `/dbs/{rid}`
    ///
    /// Returns `None` if this is a name-based reference.
    pub fn rid_based_path(&self) -> Option<String> {
        self.0.id.rid().map(|r| format!("/dbs/{}", r))
    }
}

// =============================================================================
// ContainerReference
// =============================================================================

/// A resolved reference to a Cosmos DB container.
///
/// Always carries the RID-based identifiers for the container and its parent
/// database, along with immutable container properties (partition key definition
/// and unique key policy). When the container was resolved by name, the name-based
/// identifiers (parent database name and name-based path) are carried too; when it
/// was resolved purely by RID they are absent, since the parent database name is
/// not available in that mode.
///
/// Instances are created via async factory methods that resolve the container
/// metadata from the Cosmos DB service or cache.
///
/// ## Equality and Hashing
///
/// Two `ContainerReference` values are considered equal if they refer to the same
/// account and container RID. The container name and addressing mode are
/// deliberately excluded so that a name-resolved reference and a RID-resolved
/// reference for the same physical container compare equal — they collapse to a
/// single cache or throughput-registry key.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ContainerReference(Arc<ContainerReferenceInner>);

/// Shared state behind [`ContainerReference`].
#[derive(Clone, Debug)]
struct ContainerReferenceInner {
    /// Reference to the parent account.
    account: AccountReference,
    /// The database internal RID.
    db_rid: ResourceId,
    /// The container user-provided name.
    ///
    /// Always available, even for RID-addressed references, because the service
    /// returns the container's `id` in the container read response.
    container_name: ResourceName,
    /// The container internal RID.
    container_rid: ResourceId,
    /// Partition key definition for this container.
    partition_key_definition: PartitionKeyDefinition,
    /// Vector embedding policy. `None` when the container has no policy.
    #[cfg_attr(not(feature = "__internal_native_query_plan"), allow(dead_code))]
    vector_embedding_policy: Option<VectorEmbeddingPolicy>,
    /// Pre-computed RID-based path: `/dbs/{db_rid}/colls/{container_rid}`.
    rid_based_path: Box<str>,
    /// Name-based addressing data. `Some` when the container was resolved by name,
    /// `None` when resolved purely by RID — the parent database name is unavailable
    /// in that mode, so no name-based path can be constructed.
    name_addressing: Option<NameAddressing>,
}

/// Name-based addressing data for a [`ContainerReference`].
///
/// Grouped so the database name and the pre-computed name path are either both
/// present (name mode) or both absent (RID mode) — never a mix.
#[derive(Clone, Debug)]
struct NameAddressing {
    /// The database user-provided name.
    db_name: ResourceName,
    /// Pre-computed name-based path: `/dbs/{db_name}/colls/{container_name}`.
    name_based_path: Box<str>,
}

impl PartialEq for ContainerReference {
    fn eq(&self, other: &Self) -> bool {
        // Fast path: clones of the same resolved container share one allocation.
        //
        // An account + container RID uniquely identifies a physical container,
        // independent of how it was addressed (name or RID). Keeping the name out
        // of equality ensures name-resolved and RID-resolved references for the
        // same container compare equal and collapse to one cache/registry key.
        Arc::ptr_eq(&self.0, &other.0)
            || (self.0.account == other.0.account && self.0.container_rid == other.0.container_rid)
    }
}

impl Eq for ContainerReference {}

impl Hash for ContainerReference {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.account.hash(state);
        self.0.container_rid.hash(state);
    }
}

impl ContainerReference {
    /// Creates a fully resolved container reference.
    ///
    /// All fields are required — the caller must have already resolved both
    /// name-based and RID-based identifiers (typically by reading the container
    /// from the Cosmos DB service).
    ///
    /// The immutable properties (partition key definition, unique key policy)
    /// are extracted from `container_properties` and stored internally.
    ///
    /// Not exposed publicly — use [`CosmosDriver::resolve_container()`](crate::driver::CosmosDriver::resolve_container)
    /// to obtain a resolved container reference.
    pub(crate) fn new(
        account: AccountReference,
        db_name: impl Into<ResourceName>,
        db_rid: impl Into<ResourceId>,
        container_name: impl Into<ResourceName>,
        container_rid: impl Into<ResourceId>,
        container_properties: &crate::models::ContainerProperties,
    ) -> Self {
        let db_name: ResourceName = db_name.into();
        let db_rid: ResourceId = db_rid.into();
        let container_name: ResourceName = container_name.into();
        let container_rid: ResourceId = container_rid.into();
        let name_based_path: Box<str> = format!("/dbs/{}/colls/{}", db_name, container_name).into();
        let rid_based_path: Box<str> = format!("/dbs/{}/colls/{}", db_rid, container_rid).into();
        Self(Arc::new(ContainerReferenceInner {
            account,
            db_rid,
            container_name,
            container_rid,
            partition_key_definition: container_properties.partition_key.clone(),
            vector_embedding_policy: container_properties.vector_embedding_policy.clone(),
            rid_based_path,
            name_addressing: Some(NameAddressing {
                db_name,
                name_based_path,
            }),
        }))
    }

    /// Creates a container reference addressed purely by RID.
    ///
    /// Used when a container is resolved from a RID, where the parent database
    /// *name* is not available. Only the RID-based path is constructed; the
    /// name-based accessors ([`database_name`](Self::database_name),
    /// [`name_based_path`](Self::name_based_path)) return `None`. The container's
    /// own name is still recorded because the service returns it in the container
    /// read response.
    ///
    /// Not exposed publicly — use
    /// [`CosmosDriver::resolve_container_by_rid()`](crate::driver::CosmosDriver::resolve_container_by_rid)
    /// to obtain a RID-addressed container reference.
    pub(crate) fn new_by_rid(
        account: AccountReference,
        db_rid: impl Into<ResourceId>,
        container_name: impl Into<ResourceName>,
        container_rid: impl Into<ResourceId>,
        container_properties: &crate::models::ContainerProperties,
    ) -> Self {
        let db_rid: ResourceId = db_rid.into();
        let container_name: ResourceName = container_name.into();
        let container_rid: ResourceId = container_rid.into();
        let rid_based_path: Box<str> = format!("/dbs/{}/colls/{}", db_rid, container_rid).into();
        Self(Arc::new(ContainerReferenceInner {
            account,
            db_rid,
            container_name,
            container_rid,
            partition_key_definition: container_properties.partition_key.clone(),
            vector_embedding_policy: container_properties.vector_embedding_policy.clone(),
            rid_based_path,
            name_addressing: None,
        }))
    }

    /// Returns the stored parent account.
    ///
    /// Shared container metadata may retain another client's account. Operations
    /// use the executing driver's credentials, not this account's credentials.
    /// Use [`account_endpoint()`](Self::account_endpoint) for account identity or
    /// [`CosmosDriver::account()`](crate::driver::CosmosDriver::account) for
    /// execution credentials.
    #[deprecated(
        since = "1.2.0",
        note = "Use account_endpoint() for account identity or CosmosDriver::account() for execution credentials. The stored account may belong to another client."
    )]
    pub fn account(&self) -> &AccountReference {
        self.legacy_account()
    }

    pub(crate) fn legacy_account(&self) -> &AccountReference {
        &self.0.account
    }

    /// Returns the container's account identity without its credentials.
    pub fn account_endpoint(&self) -> &AccountEndpoint {
        self.0.account.account_endpoint()
    }

    /// Returns the container name.
    pub fn name(&self) -> &str {
        self.0.container_name.as_str()
    }

    /// Returns the container RID.
    pub fn rid(&self) -> &str {
        self.0.container_rid.as_str()
    }

    /// Returns the database name, or `None` if this container was addressed by RID.
    pub fn database_name(&self) -> Option<&str> {
        self.0.name_addressing.as_ref().map(|n| n.db_name.as_str())
    }

    /// Returns the database RID.
    pub fn database_rid(&self) -> &str {
        self.0.db_rid.as_str()
    }

    /// Returns the partition key definition for this container.
    pub fn partition_key_definition(&self) -> &crate::models::PartitionKeyDefinition {
        &self.0.partition_key_definition
    }

    /// Returns the container's vector embedding policy, if any.
    #[cfg_attr(not(feature = "__internal_native_query_plan"), allow(dead_code))]
    pub(crate) fn vector_embedding_policy(&self) -> Option<&VectorEmbeddingPolicy> {
        self.0.vector_embedding_policy.as_ref()
    }

    /// Returns the name-based relative path `/dbs/{db_name}/colls/{container_name}`,
    /// or `None` if this container was addressed by RID.
    pub fn name_based_path(&self) -> Option<&str> {
        self.0
            .name_addressing
            .as_ref()
            .map(|n| n.name_based_path.as_ref())
    }

    /// Returns the RID-based relative path: `/dbs/{db_rid}/colls/{container_rid}`
    pub fn rid_based_path(&self) -> &str {
        &self.0.rid_based_path
    }

    /// Returns the effective relative path for operations against this container:
    /// the name-based path when addressed by name, otherwise the RID-based path.
    ///
    /// Item and sub-resource links are built on top of this base, so item `id`s
    /// remain name-based while the container/database portion follows the
    /// container's addressing mode.
    pub fn base_path(&self) -> &str {
        match &self.0.name_addressing {
            Some(n) => &n.name_based_path,
            None => &self.0.rid_based_path,
        }
    }

    /// Returns `true` if this container was addressed purely by RID.
    pub fn is_by_rid(&self) -> bool {
        self.0.name_addressing.is_none()
    }

    /// Returns this reference re-addressed purely by RID, dropping the
    /// name-based path and parent database name.
    ///
    /// The name- and RID-addressed forms of a container describe the same
    /// physical container and differ only in how requests are routed and
    /// signed, so a reference resolved by name can be converted without
    /// re-reading the container. Used by the container cache to keep the
    /// by-RID index addressing-correct. A no-op when already RID-addressed.
    pub(crate) fn into_rid_addressed(mut self) -> Self {
        Arc::make_mut(&mut self.0).name_addressing = None;
        self
    }
}

// =============================================================================
// ItemReference
// =============================================================================

/// A reference to a Cosmos DB item (document).
///
/// Contains the container reference, partition key, and item identifier (name or RID).
/// The partition key is required because all item operations in Cosmos DB require it.
///
/// The resource link is pre-computed for efficiency.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ItemReference(Arc<ItemReferenceInner>);

/// Shared state behind [`ItemReference`].
#[derive(Debug, PartialEq, Eq, Hash)]
struct ItemReferenceInner {
    /// Reference to the parent container.
    container: ContainerReference,
    /// The partition key for the item.
    partition_key: PartitionKey,
    /// The item identifier (name or RID).
    item_identifier: ResourceIdentifier,
    /// Pre-computed resource link.
    resource_link: Box<str>,
}

impl ItemReference {
    /// Creates a new item reference by name.
    ///
    /// # Arguments
    ///
    /// * `container` - Reference to the parent container.
    /// * `partition_key` - The partition key for the item.
    /// * `item_name` - The document ID (name) of the item.
    pub fn from_name(
        container: &ContainerReference,
        partition_key: PartitionKey,
        item_name: impl Into<Cow<'static, str>>,
    ) -> Self {
        let name = ResourceName::new(item_name);
        let resource_link = format!("{}/docs/{}", container.base_path(), name).into();
        Self(Arc::new(ItemReferenceInner {
            container: container.clone(),
            partition_key,
            item_identifier: ResourceIdentifier::by_name(name),
            resource_link,
        }))
    }

    /// Creates a new item reference by RID.
    ///
    /// # Arguments
    ///
    /// * `container` - Reference to the parent container.
    /// * `partition_key` - The partition key for the item.
    /// * `item_rid` - The internal RID of the item.
    pub fn from_rid(
        container: &ContainerReference,
        partition_key: PartitionKey,
        item_rid: impl Into<Cow<'static, str>>,
    ) -> Self {
        let rid = ResourceId::new(item_rid);
        let resource_link = format!("{}/docs/{}", container.rid_based_path(), rid).into();
        Self(Arc::new(ItemReferenceInner {
            container: container.clone(),
            partition_key,
            item_identifier: ResourceIdentifier::by_rid(rid),
            resource_link,
        }))
    }

    /// Returns a reference to the parent container.
    pub fn container(&self) -> &ContainerReference {
        &self.0.container
    }

    /// Returns a reference to the parent account.
    ///
    /// The stored account does not determine the executing driver's credentials.
    #[deprecated(
        since = "1.2.0",
        note = "Use container().account_endpoint() for account identity or CosmosDriver::account() for execution credentials."
    )]
    pub fn account(&self) -> &AccountReference {
        self.0.container.legacy_account()
    }

    /// Returns a reference to the partition key.
    pub fn partition_key(&self) -> &PartitionKey {
        &self.0.partition_key
    }

    /// Returns the item name (document ID), if this is a name-based reference.
    pub fn name(&self) -> Option<&str> {
        self.0.item_identifier.name()
    }

    /// Returns the item RID, if this is a RID-based reference.
    pub fn rid(&self) -> Option<&str> {
        self.0.item_identifier.rid()
    }

    /// Returns `true` if this is a name-based reference.
    pub fn is_by_name(&self) -> bool {
        self.0.item_identifier.is_by_name()
    }

    /// Returns `true` if this is a RID-based reference.
    pub fn is_by_rid(&self) -> bool {
        self.0.item_identifier.is_by_rid()
    }

    /// Returns the pre-computed resource link for this item.
    ///
    /// For name-based references: `/dbs/{db}/colls/{coll}/docs/{item}`
    /// For RID-based references: `/dbs/{db_rid}/colls/{coll_rid}/docs/{item_rid}`
    pub fn resource_link(&self) -> &str {
        &self.0.resource_link
    }
}

// =============================================================================
// StoredProcedureReference
// =============================================================================

/// A reference to a Cosmos DB stored procedure.
///
/// Contains the parent container and either the name or RID of the stored procedure.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct StoredProcedureReference {
    /// Reference to the parent container.
    container: ContainerReference,
    /// The stored procedure identifier.
    stored_procedure_identifier: ResourceIdentifier,
    /// Pre-computed resource link.
    resource_link: String,
}

impl StoredProcedureReference {
    /// Creates a new stored procedure reference by name.
    pub fn from_name(
        container: &ContainerReference,
        stored_procedure_name: impl Into<Cow<'static, str>>,
    ) -> Self {
        let stored_procedure_name = ResourceName::new(stored_procedure_name);
        let resource_link = format!("{}/sprocs/{}", container.base_path(), stored_procedure_name);
        Self {
            container: container.clone(),
            stored_procedure_identifier: ResourceIdentifier::by_name(stored_procedure_name),
            resource_link,
        }
    }

    /// Creates a new stored procedure reference by RID.
    pub fn from_rid(
        container: &ContainerReference,
        stored_procedure_rid: impl Into<Cow<'static, str>>,
    ) -> Self {
        let stored_procedure_rid = ResourceId::new(stored_procedure_rid);
        let resource_link = format!(
            "{}/sprocs/{}",
            container.rid_based_path(),
            stored_procedure_rid
        );
        Self {
            container: container.clone(),
            stored_procedure_identifier: ResourceIdentifier::by_rid(stored_procedure_rid),
            resource_link,
        }
    }

    /// Returns a reference to the parent container.
    pub fn container(&self) -> &ContainerReference {
        &self.container
    }

    /// Returns a reference to the parent account.
    ///
    /// The stored account does not determine the executing driver's credentials.
    #[deprecated(
        since = "1.2.0",
        note = "Use container().account_endpoint() for account identity or CosmosDriver::account() for execution credentials."
    )]
    pub fn account(&self) -> &AccountReference {
        self.container.legacy_account()
    }

    /// Returns the stored procedure name, if this is a name-based reference.
    pub fn name(&self) -> Option<&str> {
        self.stored_procedure_identifier.name()
    }

    /// Returns the stored procedure RID, if this is a RID-based reference.
    pub fn rid(&self) -> Option<&str> {
        self.stored_procedure_identifier.rid()
    }

    /// Returns `true` if this is a name-based reference.
    pub fn is_by_name(&self) -> bool {
        self.stored_procedure_identifier.is_by_name()
    }

    /// Returns `true` if this is a RID-based reference.
    pub fn is_by_rid(&self) -> bool {
        self.stored_procedure_identifier.is_by_rid()
    }

    /// Returns the pre-computed resource link for this stored procedure.
    ///
    /// For name-based references: `/dbs/{db}/colls/{coll}/sprocs/{name}`
    /// For RID-based references: `/dbs/{db_rid}/colls/{coll_rid}/sprocs/{rid}`
    pub fn resource_link(&self) -> &str {
        &self.resource_link
    }
}

// =============================================================================
// TriggerReference
// =============================================================================

/// A reference to a Cosmos DB trigger resource.
///
/// Contains the parent container and either the name or RID of the trigger.
/// This type is for referencing trigger definitions.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct TriggerReference {
    /// Reference to the parent container.
    container: ContainerReference,
    /// The trigger identifier.
    trigger_identifier: ResourceIdentifier,
    /// Pre-computed resource link.
    resource_link: String,
}

impl TriggerReference {
    /// Creates a new trigger reference by name.
    pub fn from_name(
        container: &ContainerReference,
        trigger_name: impl Into<Cow<'static, str>>,
    ) -> Self {
        let trigger_name = ResourceName::new(trigger_name);
        let resource_link = format!("{}/triggers/{}", container.base_path(), trigger_name);
        Self {
            container: container.clone(),
            trigger_identifier: ResourceIdentifier::by_name(trigger_name),
            resource_link,
        }
    }

    /// Creates a new trigger reference by RID.
    pub fn from_rid(
        container: &ContainerReference,
        trigger_rid: impl Into<Cow<'static, str>>,
    ) -> Self {
        let trigger_rid = ResourceId::new(trigger_rid);
        let resource_link = format!("{}/triggers/{}", container.rid_based_path(), trigger_rid);
        Self {
            container: container.clone(),
            trigger_identifier: ResourceIdentifier::by_rid(trigger_rid),
            resource_link,
        }
    }

    /// Returns a reference to the parent container.
    pub fn container(&self) -> &ContainerReference {
        &self.container
    }

    /// Returns a reference to the parent account.
    ///
    /// The stored account does not determine the executing driver's credentials.
    #[deprecated(
        since = "1.2.0",
        note = "Use container().account_endpoint() for account identity or CosmosDriver::account() for execution credentials."
    )]
    pub fn account(&self) -> &AccountReference {
        self.container.legacy_account()
    }

    /// Returns the trigger name, if this is a name-based reference.
    pub fn name(&self) -> Option<&str> {
        self.trigger_identifier.name()
    }

    /// Returns the trigger RID, if this is a RID-based reference.
    pub fn rid(&self) -> Option<&str> {
        self.trigger_identifier.rid()
    }

    /// Returns `true` if this is a name-based reference.
    pub fn is_by_name(&self) -> bool {
        self.trigger_identifier.is_by_name()
    }

    /// Returns `true` if this is a RID-based reference.
    pub fn is_by_rid(&self) -> bool {
        self.trigger_identifier.is_by_rid()
    }

    /// Returns the pre-computed resource link for this trigger.
    pub fn resource_link(&self) -> &str {
        &self.resource_link
    }
}

// =============================================================================
// UdfReference (User-Defined Function)
// =============================================================================

/// A reference to a Cosmos DB user-defined function (UDF).
///
/// Contains the parent container and either the name or RID of the UDF.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct UdfReference {
    /// Reference to the parent container.
    container: ContainerReference,
    /// The UDF identifier.
    udf_identifier: ResourceIdentifier,
    /// Pre-computed resource link.
    resource_link: String,
}

impl UdfReference {
    /// Creates a new UDF reference by name.
    pub fn from_name(
        container: &ContainerReference,
        udf_name: impl Into<Cow<'static, str>>,
    ) -> Self {
        let udf_name = ResourceName::new(udf_name);
        let resource_link = format!("{}/udfs/{}", container.base_path(), udf_name);
        Self {
            container: container.clone(),
            udf_identifier: ResourceIdentifier::by_name(udf_name),
            resource_link,
        }
    }

    /// Creates a new UDF reference by RID.
    pub fn from_rid(container: &ContainerReference, udf_rid: impl Into<Cow<'static, str>>) -> Self {
        let udf_rid = ResourceId::new(udf_rid);
        let resource_link = format!("{}/udfs/{}", container.rid_based_path(), udf_rid);
        Self {
            container: container.clone(),
            udf_identifier: ResourceIdentifier::by_rid(udf_rid),
            resource_link,
        }
    }

    /// Returns a reference to the parent container.
    pub fn container(&self) -> &ContainerReference {
        &self.container
    }

    /// Returns a reference to the parent account.
    ///
    /// The stored account does not determine the executing driver's credentials.
    #[deprecated(
        since = "1.2.0",
        note = "Use container().account_endpoint() for account identity or CosmosDriver::account() for execution credentials."
    )]
    pub fn account(&self) -> &AccountReference {
        self.container.legacy_account()
    }

    /// Returns the UDF name, if this is a name-based reference.
    pub fn name(&self) -> Option<&str> {
        self.udf_identifier.name()
    }

    /// Returns the UDF RID, if this is a RID-based reference.
    pub fn rid(&self) -> Option<&str> {
        self.udf_identifier.rid()
    }

    /// Returns `true` if this is a name-based reference.
    pub fn is_by_name(&self) -> bool {
        self.udf_identifier.is_by_name()
    }

    /// Returns `true` if this is a RID-based reference.
    pub fn is_by_rid(&self) -> bool {
        self.udf_identifier.is_by_rid()
    }

    /// Returns the pre-computed resource link for this UDF.
    pub fn resource_link(&self) -> &str {
        &self.resource_link
    }
}

// =============================================================================
// PartitionKeyRangeReference
// =============================================================================

/// A reference to a Cosmos DB partition key range.
///
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PartitionKeyRangeReference {
    /// Reference to the parent container.
    container: ContainerReference,
    /// The partition key range identifier.
    range_id: ResourceName,
}

impl PartitionKeyRangeReference {
    /// Creates a new partition key range reference from a range ID.
    pub fn from_range_id(
        container: &ContainerReference,
        range_id: impl Into<Cow<'static, str>>,
    ) -> Self {
        let range_id = ResourceName::new(range_id);
        Self {
            container: container.clone(),
            range_id,
        }
    }

    /// Returns a reference to the parent container.
    pub fn container(&self) -> &ContainerReference {
        &self.container
    }

    /// Returns a reference to the parent account.
    ///
    /// The stored account does not determine the executing driver's credentials.
    #[deprecated(
        since = "1.2.0",
        note = "Use container().account_endpoint() for account identity or CosmosDriver::account() for execution credentials."
    )]
    pub fn account(&self) -> &AccountReference {
        self.container.legacy_account()
    }

    /// Returns the partition key range ID.
    pub fn range_id(&self) -> &str {
        self.range_id.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ContainerProperties, PartitionKeyDefinition};
    use url::Url;

    fn make_container_reference() -> ContainerReference {
        let account = AccountReference::with_account_key(
            Url::parse("https://example.documents.azure.com:443/").unwrap(),
            "test-key",
        );
        let partition_key: PartitionKeyDefinition =
            serde_json::from_str(r#"{"paths":["/tenantId"]}"#).unwrap();
        let container_properties = ContainerProperties {
            id: "my-container".into(),
            partition_key,
            vector_embedding_policy: None,
            system_properties: Default::default(),
        };

        ContainerReference::new(
            account,
            "my-db",
            "db-rid",
            "my-container",
            "container-rid",
            &container_properties,
        )
    }

    fn make_container_reference_by_rid() -> ContainerReference {
        let account = AccountReference::with_account_key(
            Url::parse("https://example.documents.azure.com:443/").unwrap(),
            "test-key",
        );
        let partition_key: PartitionKeyDefinition =
            serde_json::from_str(r#"{"paths":["/tenantId"]}"#).unwrap();
        let container_properties = ContainerProperties {
            id: "my-container".into(),
            partition_key,
            vector_embedding_policy: None,
            system_properties: Default::default(),
        };

        ContainerReference::new_by_rid(
            account,
            "db-rid",
            "my-container",
            "container-rid",
            &container_properties,
        )
    }

    #[test]
    fn container_read_keeps_vector_embedding_policy() {
        let account = AccountReference::with_account_key(
            Url::parse("https://example.documents.azure.com:443/").unwrap(),
            "test-key",
        );
        let policy_json = serde_json::json!({
            "vectorEmbeddings": [{
                "path": "/v",
                "dataType": "float32",
                "dimensions": 3,
                "distanceFunction": "euclidean",
                "futureEmbeddingKnob": true
            }],
            "futurePolicyKnob": 1
        });
        let container_properties: ContainerProperties = serde_json::from_value(serde_json::json!({
            "id": "c",
            "partitionKey": { "paths": ["/pk"] },
            "vectorEmbeddingPolicy": policy_json
        }))
        .unwrap();
        let container =
            ContainerReference::new(account, "db", "db-rid", "c", "c-rid", &container_properties);

        let policy = container.vector_embedding_policy().unwrap();
        assert_eq!(policy.vector_embeddings[0].path, "/v");
        assert_eq!(policy.vector_embeddings[0].dimensions, Some(3));
        assert_eq!(
            policy.vector_embeddings[0].distance_function.as_deref(),
            Some("euclidean")
        );
        // Fields the driver does not model round-trip to the query planner unchanged.
        assert_eq!(serde_json::to_value(policy).unwrap(), policy_json);
        assert!(make_container_reference()
            .vector_embedding_policy()
            .is_none());
    }

    #[test]
    fn container_partition_key_definition_is_available() {
        let container = make_container_reference();
        let partition_key_definition = container.partition_key_definition();

        assert_eq!(partition_key_definition.paths().len(), 1);
        assert_eq!(partition_key_definition.paths()[0].as_ref(), "/tenantId");
    }

    #[test]
    fn named_container_exposes_name_addressing() {
        let container = make_container_reference();

        assert!(!container.is_by_rid());
        assert_eq!(container.name(), "my-container");
        assert_eq!(container.database_name(), Some("my-db"));
        assert_eq!(
            container.name_based_path(),
            Some("/dbs/my-db/colls/my-container")
        );
        assert_eq!(
            container.rid_based_path(),
            "/dbs/db-rid/colls/container-rid"
        );
        // Base path follows the name-based path in name mode.
        assert_eq!(container.base_path(), "/dbs/my-db/colls/my-container");
    }

    #[test]
    fn rid_container_has_no_name_addressing() {
        let container = make_container_reference_by_rid();

        assert!(container.is_by_rid());
        // The container's own name is still available from the read response.
        assert_eq!(container.name(), "my-container");
        // But the parent database name and name-based path are not.
        assert_eq!(container.database_name(), None);
        assert_eq!(container.name_based_path(), None);
        assert_eq!(container.database_rid(), "db-rid");
        // Base path falls back to the RID-based path in RID mode.
        assert_eq!(container.base_path(), "/dbs/db-rid/colls/container-rid");
    }

    #[test]
    fn name_and_rid_references_to_same_container_are_equal() {
        // Equality keys on account + container RID only, so a name-resolved and a
        // RID-resolved reference to the same physical container must be equal and
        // hash identically (they share one cache/registry slot).
        let by_name = make_container_reference();
        let by_rid = make_container_reference_by_rid();

        assert_eq!(by_name, by_rid);

        let hash = |c: &ContainerReference| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            c.hash(&mut hasher);
            hasher.finish()
        };
        assert_eq!(hash(&by_name), hash(&by_rid));
    }
}
