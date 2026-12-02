# Malachite Testing Notes

This directory collects notes on testing and experimenting with Malachite.
Please see [QA](../../qa) for more comprehensive testing.

- [Testing Malachite locally with Docker](./local.md)

## Test Placement

Use the shape of a test, rather than the crate it belongs to, to choose its location:

- Put a self-contained test of a data structure, helper, or private implementation detail in an inline `#[cfg(test)]` module beside the code it covers.
- Put a test that exercises public APIs across modules or components in the crate's `tests/` directory. A `tests/it/` subdirectory is appropriate for a grouped orchestration suite, but is not required for every external test.
- Keep multi-node application scenarios in `code/crates/test/tests/it/`, where they use the test framework.

When an inline test suite becomes large, keep its `#[cfg(test)]` module beside the implementation and give it a `#[path = "..._tests.rs"]` attribute to store the test cases in a separate file. See `code/crates/core-votekeeper/src/count.rs` and `count_tests.rs` for an example.

Apply this convention to every new test and correct mismatched placement in any implementation area a PR touches. Do not leave a known mismatch in touched code solely to keep a diff smaller.
