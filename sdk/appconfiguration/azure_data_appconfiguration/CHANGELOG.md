# Release History

## 0.1.0 (Unreleased)

### Features Added

- Initial generated client with Microsoft Entra ID authentication and operations for key-values, keys, labels, revisions, locks, and snapshots.
- Align client, setting, snapshot, label, and operation names with .NET SDK terminology while retaining Rust naming conventions.
- Return `ConfigurationClientDeleteConfigurationSettingResult` from `delete_configuration_setting` to distinguish a deleted setting (HTTP 200) from no content (HTTP 204).
