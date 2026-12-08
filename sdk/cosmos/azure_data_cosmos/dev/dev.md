### Running Live Tests for Azure Data Cosmos

1. Create an account (and optionally a database). When using the emulator, the test framework automatically creates a default database (`emulator-test-db`) if one does not already exist. For cloud accounts you can create a database using:
   - [Azure Portal](https://portal.azure.com)
   - [Azure CLI](https://learn.microsoft.com/cli/azure)
   - [Azure ARM](https://learn.microsoft.com/azure/cosmos-db/quick-create-template)
1. Optionally set the `DATABASE_NAME` environment variable to the name of the database to use. If not set, it defaults to `emulator-test-db`.
1. Set the `RUSTFLAGS` environment variable to `"--cfg=test_category=\"emulator\" --cfg=test_category=\"multi_write\""`. Without this, the tests will still compile but will be **ignored at runtime**.
1. Set the `RUST_TEST_THREADS` environment variable to `1` to ensure tests run serially.
1. Set the `AZURE_COSMOS_CONNECTION_STRING` environment variable to your Cosmos DB connection string.
1. Set the `ACCOUNT_HOST` environment variable to your Cosmos DB account host.
1. Run the tests using the following command using the specific `nightly` toolchain from [eng/scripts/Language-Settings.ps1](https://github.com/Azure/azure-sdk-for-rust/blob/main/eng/scripts/Language-Settings.ps1) e.g., `nightly-2026-04-14`:

   ```bash
   cargo +nightly-2026-04-14 test --lib --bins --tests --examples --package azure_data_cosmos --all-features --no-fail-fast -- --format json -Z unstable-options --nocapture
   ```

### Running Change Feed Processor Tests

Change feed processor (CFP) support is gated behind the `unstable_change_feed_processor` feature. Design contracts live in `sdk/cosmos/docs/specs/cfp-single-worker/index.md`.

#### Local tests (in-process emulator)

```powershell
cargo test -p azure_data_cosmos --all-features --lib change_feed::
cargo test -p azure_data_cosmos --all-features --test change_feed_lease_store --test change_feed_processor_e2e
cargo test -p azure_data_cosmos_driver -p azure_data_cosmos_driver_native --all-features --lib -- change_feed diagnostics::processor
```

Common narrower `--lib` selectors in `azure_data_cosmos`: `change_feed::processor::tests::builder`, `change_feed::processor::tests::initialization`, `change_feed::processor::tests::ownership`, `change_feed::processor::tests::processing`, `change_feed::processor::tests::shutdown`, `change_feed::processor::tests::deferred`, `change_feed::processor::tests::topology`, and `change_feed::processor::tests::diagnostics`.

#### Live CFP tests (real Cosmos DB account)

The in-process emulator does not cover full All Versions and Deletes (AVAD) history/TTL, `If-Modified-Since` timestamp filtering, or real physical partition splits.

1. Set `AZURE_COSMOS_CONNECTION_STRING` for a test account.
2. Create a temporary database (`DATABASE_NAME`) with `source` and `leases` containers partitioned by `/id` (without a positive default TTL on `leases`).
3. Run the CFP suite with `AZURE_COSMOS_CFP_LIVE=1`:

   ```powershell
   $env:AZURE_COSMOS_CFP_LIVE = '1'
   cargo test -p azure_data_cosmos --all-features --lib change_feed::processor::tests -- --nocapture --test-threads=1
   ```

4. **Ignored live split tests** (8 cases across Latest Version / AVAD, Eager / Deferred, and HashMap / Cosmos lease stores): each scales a dedicated source container above `initial_partitions * 10,000` RU/s. Select only the subset you intend to run (for example `cfp_service_split_latest_` or `cfp_service_split_deferred_avad_`):

   ```powershell
   $env:AZURE_COSMOS_TEST_MODE = 'required'
   $env:COSMOS_CFP_SPLIT_APPROVED_TARGET_RU = '13000'
   $env:COSMOS_CFP_SPLIT_APPROVED_SECONDS = '2400'
   cargo test -p azure_data_cosmos --all-features --test split cfp_service_split_latest_ -- --ignored --nocapture --test-threads=1
   ```

5. **Public-API E2E suite** (`tests/change_feed_processor_e2e.rs`, 14 tests covering processor + estimator across `InMemory` and `CosmosContainer` lease stores): runs against the in-memory emulator by default, or against a live Cosmos DB account when `AZURE_COSMOS_TEST_MODE=required` and `AZURE_COSMOS_CONNECTION_STRING` are set.
6. Delete temporary databases afterward (including after failed runs) and unset `AZURE_COSMOS_CFP_LIVE`.

### Common Issues

Using Windows, you might run into OpenSSL errors like:

```text
error: failed to run custom build command for `openssl-sys v0.9.x`
  Could not find directory of OpenSSL installation, and this `-sys` crate cannot
  proceed without this knowledge.
```

Ensure you have a proper installation of OpenSSL and that the relevant environment variables are set:

| Variable | Example Value |
| --- | --- |
| `OPENSSL_DIR` | `C:\Program Files\OpenSSL-Win64` |
| `OPENSSL_LIB_DIR` | `C:\Program Files\OpenSSL-Win64\lib` |
| `OPENSSL_INCLUDE_DIR` | `C:\Program Files\OpenSSL-Win64\include` |

### Useful Commands

- `cargo fmt --all`: Format the code according to Rust's standard formatting guidelines.
- `cargo clippy --workspace --all-features --all-targets --keep-going --no-deps`: Run Clippy to catch common mistakes and improve code quality.
