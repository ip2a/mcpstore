// Vendored from openai/mcpfs (Apache-2.0), vfs/src/catalog_budget.rs and
// vfs/src/catalog_budget/writer.rs. See UPSTREAM.md.
// Local changes: the error type; one publication runs on one task, so the
// allowance is not shared; `charge_page` serves upstream's VFS pagination.

use std::cell::Cell;
use std::io::{self, BufWriter, Write};

use super::Result;

/// Upstream's cumulative discovery and projection allowance for one publication.
pub(crate) const MAX_CATALOG_BYTES: usize = 64 * 1024 * 1024;

/// Cumulative allowance for everything a publication writes except resource
/// contents.
#[derive(Debug)]
pub(crate) struct CatalogBudget(Cell<usize>);

impl Default for CatalogBudget {
    fn default() -> Self {
        Self::with_limit(MAX_CATALOG_BYTES)
    }
}

impl CatalogBudget {
    pub(crate) fn with_limit(limit: usize) -> Self {
        Self(Cell::new(limit))
    }

    pub(crate) fn remaining(&self) -> usize {
        self.0.get()
    }

    pub(crate) fn charge(&self, bytes: usize) -> Result<()> {
        let remaining = self
            .0
            .get()
            .checked_sub(bytes)
            .ok_or("catalog exceeds mount byte limit")?;
        self.0.set(remaining);
        Ok(())
    }

    /// Charge serialized output before extending its backing vector.
    pub(crate) fn write_bytes(
        &self,
        encode: impl FnOnce(&mut dyn Write) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        {
            let mut writer = BufWriter::new(BudgetWriter {
                bytes: &mut bytes,
                budget: self,
            });
            encode(&mut writer)?;
            writer.flush()?;
        }
        Ok(bytes)
    }
}

struct BudgetWriter<'a> {
    bytes: &'a mut Vec<u8>,
    budget: &'a CatalogBudget,
}

impl Write for BudgetWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.budget
            .charge(bytes.len())
            .map_err(|cause| io::Error::other(cause.to_string()))?;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_reservations_preserve_the_remainder() {
        let budget = CatalogBudget::with_limit(20);
        budget.charge(12).unwrap();
        assert!(budget.charge(usize::MAX).is_err());
        budget.charge(8).unwrap();
        assert_eq!(budget.remaining(), 0);
        assert!(budget.charge(1).is_err());
        assert_eq!(budget.remaining(), 0);
    }

    #[test]
    fn write_bytes_counts_serialized_output_once() {
        let budget = CatalogBudget::with_limit(6);
        let bytes = budget
            .write_bytes(|out| Ok(serde_json::to_writer(out, &serde_json::json!([1]))?))
            .unwrap();
        assert_eq!(bytes, b"[1]");
        assert_eq!(budget.remaining(), 3);
        assert!(budget.write_bytes(|_| Ok(())).is_ok());
        assert!(budget
            .write_bytes(|out| Ok(out.write_all(b"1234")?))
            .is_err());
    }
}
