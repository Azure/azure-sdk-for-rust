// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

@minLength(1)
@maxLength(36)
param baseName string = resourceGroup().name
param testApplicationOid string
param location string = resourceGroup().location
param sku string = 'Standard'
@minLength(3)
@maxLength(13)
param azConfigPrefix string = 'azconfig-rust'

var appConfigurationDataOwnerRoleId = '5ae67dd6-50cb-40e7-96ff-dc2bfa4b606b'

resource store 'Microsoft.AppConfiguration/configurationStores@2024-06-01' = {
  name: '${baseName}-${azConfigPrefix}'
  location: location
  sku: {
    name: sku
  }
  properties: {
    disableLocalAuth: true
    dataPlaneProxy: {
      authenticationMode: 'Pass-through'
      privateLinkDelegation: 'Disabled'
    }
  }
}

resource dataOwner 'Microsoft.Authorization/roleAssignments@2022-04-01' = {
  name: guid(store.id, appConfigurationDataOwnerRoleId, testApplicationOid)
  scope: store
  properties: {
    roleDefinitionId: subscriptionResourceId('Microsoft.Authorization/roleDefinitions', appConfigurationDataOwnerRoleId)
    principalId: testApplicationOid
    principalType: 'ServicePrincipal'
  }
}

output AZURE_APPCONFIG_ENDPOINT string = store.properties.endpoint
