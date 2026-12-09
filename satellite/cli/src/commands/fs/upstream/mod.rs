//! File-projection rules vendored from openai/mcpfs (Apache-2.0) at a pinned
//! revision. `UPSTREAM.md` records the source revision and every local change.

pub(crate) type Result<T> = std::result::Result<T, crate::BoxErr>;

/// Upstream reports caller errors with anyhow; the vendored code keeps the
/// crate's boxed error instead of adding that dependency.
mod macros {
    macro_rules! ensure {
        ($condition:expr, $message:literal $(, $arg:expr)* $(,)?) => {
            if !($condition) {
                return Err(format!($message $(, $arg)*).into());
            }
        };
        ($condition:expr, $error:expr) => {
            if !($condition) {
                return Err($error.into());
            }
        };
    }

    macro_rules! bail {
        ($message:literal $(, $arg:expr)* $(,)?) => {
            return Err(format!($message $(, $arg)*).into())
        };
        ($error:expr) => {
            return Err($error.into())
        };
    }

    pub(crate) use {bail, ensure};
}

pub(crate) use macros::{bail, ensure};

/// Largest tool argument the driver accepts.
pub(crate) const MAX_TOOL_INPUT: usize = 8 * 1024 * 1024;

mod catalog_budget;
// The driver — `fs invoke`, `fs search` — consumes the argument decoder, the
// matcher and the result selection. It is wired in with the driver.
#[allow(dead_code)]
mod result;
#[allow(dead_code)]
pub(crate) mod search;
#[allow(dead_code)]
pub(crate) mod tool;
pub(crate) mod tree;

pub(crate) use catalog_budget::{CatalogBudget, MAX_CATALOG_BYTES};
pub(crate) use result::resource_data;
