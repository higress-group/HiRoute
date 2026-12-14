//! Shared synthetic source fixture; real PG acceptance is executed by the owner.
#[allow(dead_code)]
pub(super) mod common {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../management-storage/tests/repository/common.rs"
    ));
}

mod saved_management;
mod saved_native_budget;
