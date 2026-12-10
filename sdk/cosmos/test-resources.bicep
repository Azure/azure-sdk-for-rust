// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

param baseName string

@description('Flag to enable or disable automatic failover on CosmosDB Account')
param enableAutomaticFailover bool = false

@description('Flag to enable or disable multiple write locations on CosmosDB Account')
param enableMultipleWriteLocations bool = false

@description('Enable continuous backup mode. This is a prerequisite for the AllVersionsAndDeletes (full-fidelity) change feed, but is not sufficient on its own: the account also needs the enableAllVersionsAndDeletesChangeFeed property, which may require subscription allowlisting. With continuous backup on, the change feed retention window is derived from the backup retention, so containers must not also set changeFeedPolicy.retentionDuration. Incompatible with multiple write locations.')
param enableContinuousBackup bool = false

@description('Dictates which tests run for this resource')
param testCategory string = 'emulator'

@description('Default Cosmosdb Account level consistency')
param defaultConsistencyLevel string = 'Session'

@description('Enable multiple regions, default value is false')
param enableMultipleRegions bool = false

@description('Disable account-key authentication so tests must use Microsoft Entra ID')
param disableLocalAuth bool = false

@description('Enable the partition merge preview on the Cosmos DB account')
param enablePartitionMerge bool = false

@description('Location for the Cosmos DB account.')
param location string = resourceGroup().location

@description('The api version to be used by Bicep to create resources')
param apiVersion string = '2026-03-15'

@description('The principal to assign the role to. This is application object id.')
param testApplicationOid string

var databaseName = 'shared-test-db${uniqueString(resourceGroup().id)}'
var accountName = toLower(baseName)
var resourceId = cosmosAccount.id
var singleRegionConfiguration = [
  {
    locationName: 'East US 2'
    provisioningState: 'Succeeded'
    failoverPriority: 0
    isZoneRedundant: false
  }
]
var multiRegionConfiguration = [
  {
    locationName: 'East US 2'
    provisioningState: 'Succeeded'
    failoverPriority: 0
    isZoneRedundant: false
  }
  {
    locationName: 'West US 3'
    provisioningState: 'Succeeded'
    failoverPriority: 1
    isZoneRedundant: false
  }
]
var locationsConfiguration = (enableMultipleRegions ? multiRegionConfiguration : singleRegionConfiguration)
var backupPolicy = (enableContinuousBackup ? {
  type: 'Continuous'
  continuousModeProperties: {
    tier: 'Continuous7Days'
  }
} : {
  type: 'Periodic'
  periodicModeProperties: {
    backupIntervalInMinutes: 240
    backupRetentionIntervalInHours: 8
    backupStorageRedundancy: 'Geo'
  }
})
var roleDefinitionId = guid(baseName, 'roleDefinitionId')
var roleAssignmentId = guid(baseName, 'roleAssignmentId')
var roleDefinitionName = 'ExpandedRbacActions'

resource cosmosAccount 'Microsoft.DocumentDB/databaseAccounts@2026-03-15' = {
  name: toLower(accountName)
  location: location
  kind: 'GlobalDocumentDB'
  properties: {
    publicNetworkAccess: 'Enabled'
    enableAutomaticFailover: enableAutomaticFailover
    enableMultipleWriteLocations: enableMultipleWriteLocations
    isVirtualNetworkFilterEnabled: false
    disableKeyBasedMetadataWriteAccess: false
    disableLocalAuth: disableLocalAuth
    enableFreeTier: false
    enableAnalyticalStorage: false
    enablePartitionMerge: enablePartitionMerge
    databaseAccountOfferType: 'Standard'
    consistencyPolicy: {
      defaultConsistencyLevel: defaultConsistencyLevel
    }
    capabilities: enablePartitionMerge ? [] : [
      { name: 'EnableNoSQLVectorSearch' }
      { name: 'EnableNoSQLFullTextSearch' }
    ]
    locations: locationsConfiguration
    backupPolicy: backupPolicy
  }
}

resource database 'Microsoft.DocumentDB/databaseAccounts/sqlDatabases@2024-02-15-preview' = {
  parent: cosmosAccount
  name: databaseName
  properties: {
    resource: {
      id: databaseName
    }
  }
}

resource accountName_roleDefinitionId 'Microsoft.DocumentDB/databaseAccounts/sqlRoleDefinitions@2023-04-15' = {
  parent: cosmosAccount
  name: roleDefinitionId
  properties: {
    roleName: roleDefinitionName
    type: 'CustomRole'
    assignableScopes: [
      cosmosAccount.id
    ]
    permissions: [
      {
        dataActions: [
          'Microsoft.DocumentDB/databaseAccounts/readMetadata'
          'Microsoft.DocumentDB/databaseAccounts/throughputSettings/read'
          'Microsoft.DocumentDB/databaseAccounts/sqlDatabases/containers/*'
          'Microsoft.DocumentDB/databaseAccounts/sqlDatabases/containers/executeQuery'
          'Microsoft.DocumentDB/databaseAccounts/sqlDatabases/containers/items/*'
        ]
      }
    ]
  }
}

resource accountName_roleAssignmentId 'Microsoft.DocumentDB/databaseAccounts/sqlRoleAssignments@2023-04-15' = {
  parent: cosmosAccount
  name: guid(resourceGroup().id, roleAssignmentId, testApplicationOid)
  properties: {
    roleDefinitionId: accountName_roleDefinitionId.id
    principalId: testApplicationOid
    scope: cosmosAccount.id
  }
}

output COSMOS_RUSTFLAGS string = '--cfg=test_category="${testCategory}" --cfg=cosmos_aad_supported'
output DATABASE_NAME string = databaseName
output AZURE_COSMOS_CONNECTION_STRING string = disableLocalAuth ? '' : 'AccountEndpoint=${reference(resourceId, apiVersion).documentEndpoint};AccountKey=${listKeys(resourceId, apiVersion).primaryMasterKey};'
output ACCOUNT_HOST string = reference(resourceId, apiVersion).documentEndpoint
output COSMOS_ACCOUNT_NAME string = cosmosAccount.name
output COSMOS_SUBSCRIPTION_ID string = subscription().subscriptionId
output COSMOS_RESOURCE_GROUP string = resourceGroup().name
output COSMOS_LOCATION string = location
output COSSPEC_DEPLOYED_ACCOUNT_REGIONS string = join(map(locationsConfiguration, region => region.locationName), ';')
output AZURE_COSMOS_DEFAULT_CONSISTENCY string = defaultConsistencyLevel
