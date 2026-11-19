use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentationStatistics {
    documentation_file_count: u64,
    #[serde(with = "time::serde::rfc3339")]
    last_updated: OffsetDateTime,
}

impl DocumentationStatistics {
    pub fn documentation_file_count(&self) -> u64 {
        self.documentation_file_count
    }

    pub fn last_updated(&self) -> OffsetDateTime {
        self.last_updated
    }

    pub fn new(documentation_file_count: u64) -> Self {
        Self {
            documentation_file_count,
            last_updated: OffsetDateTime::now_utc(),
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn new_at(documentation_file_count: u64, last_updated: OffsetDateTime) -> Self {
        Self {
            documentation_file_count,
            last_updated,
        }
    }
}
