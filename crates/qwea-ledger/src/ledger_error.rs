use std::path::PathBuf;

/// Failure in the ledger, price table or footprint table.
#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    /// A database operation failed.
    #[error("ledger database")]
    Sqlite(#[from] rusqlite::Error),
    /// The database was written by a newer schema version than this build knows.
    #[error("ledger schema version {found} is newer than supported {supported}")]
    SchemaTooNew {
        /// `user_version` found in the file.
        found: i64,
        /// Highest version this build can read.
        supported: i64,
    },
    /// A file or directory could not be read or created.
    #[error("{}", path.display())]
    Io {
        /// File or directory involved.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// A TOML table is malformed or has a missing or wrong-typed key.
    #[error("{origin}")]
    Toml {
        /// Path of the file, or a name for a built-in table.
        origin: String,
        /// Underlying error.
        source: toml::de::Error,
    },
    /// A table parsed but holds an unusable value.
    #[error("{origin}: {reason}")]
    Invalid {
        /// Path of the file, or a name for a built-in table.
        origin: String,
        /// What is wrong.
        reason: String,
    },
    /// The writer thread panicked before it could be joined.
    #[error("ledger writer thread panicked")]
    WriterPanicked,
    /// A stored OAuth credential is malformed or unusable.
    #[error("OAuth credential: {0}")]
    OAuth(String),
}

#[cfg(test)]
mod test {
    use std::error::Error;

    use super::LedgerError;

    #[test]
    fn display_omits_source() {
        let e = LedgerError::Io {
            path: "/x/ledger.db".into(),
            source: std::io::Error::other("disk gone"),
        };
        assert_eq!(e.to_string(), "/x/ledger.db");
        assert_eq!(
            e.source().map(ToString::to_string).as_deref(),
            Some("disk gone")
        );
        let e = LedgerError::from(rusqlite::Error::InvalidQuery);
        assert_eq!(e.to_string(), "ledger database");
        assert!(e.source().is_some());
    }
}
