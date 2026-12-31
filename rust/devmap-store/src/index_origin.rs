//! Whether a store's index was made from the files of the checkout it is in.
//!
//! Everything in a store is vouched for by the store itself: the rows, and the
//! hashes that say which file contents they describe. That is enough for a reader
//! that only wants answers. It is not enough for one that decides by them, such as
//! DevCouncil's write gate, because whoever made the file chose both. So the store
//! records where its index came from, and the record follows three rules:
//!
//! * `built` is written once, when devmap creates the file empty. Nothing turns
//!   another record into it. An index that was made elsewhere stays so until
//!   `devmap build --full` writes a new file, because a build into the old one
//!   reuses rows by digests that are stored beside them.
//! * Every copy goes through [`crate::seed::rebind_staged`], which replaces the
//!   record whatever the copied file claims.
//! * It counts only while the checkout it names is the store's owner. A devmap that
//!   does not know the record rebinds a copy and leaves it naming the old checkout.
//!
//! A store without a record is from before it existed, and says so.

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Result};
use serde_json::json;

use crate::schema::INDEX_ORIGIN_TABLE;
use crate::Store;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginKind {
    /// Made by builds of this checkout, in a file devmap created for it.
    Built,
    /// Copied from the store of this worktree's main checkout, which was built
    /// there. Whether that store is out of reach is for the reader to judge.
    Seeded,
    /// Copied from anywhere else, or made for another checkout.
    Imported,
    /// The store has no record, or none that can be read.
    Unrecorded,
}

impl OriginKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Built => "built",
            Self::Seeded => "seeded",
            Self::Imported => "imported",
            Self::Unrecorded => "unrecorded",
        }
    }
}

/// What `devmap status` reports as `index_origin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexOrigin {
    pub kind: OriginKind,
    /// The checkout the store belongs to.
    pub repo_root: Option<String>,
    /// For [`OriginKind::Seeded`], the store file it was copied from.
    pub donor: Option<String>,
}

impl IndexOrigin {
    pub(crate) fn unreadable() -> Self {
        Self {
            kind: OriginKind::Unrecorded,
            repo_root: None,
            donor: None,
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "kind": self.kind.as_str(),
            "repo_root": self.repo_root,
            "donor": self.donor,
        })
    }
}

/// Where the bytes of a store that is being placed were copied from.
#[derive(Clone, Copy, Debug)]
pub enum CopiedFrom<'a> {
    /// The store file `store` of `root`, the main checkout of the worktree the copy
    /// is for.
    MainCheckout { root: &'a Path, store: &'a Path },
    /// An archive, or any other checkout.
    Elsewhere,
}

impl Store {
    /// Where this store's index came from.
    pub fn index_origin(&self) -> Result<IndexOrigin> {
        let conn = crate::db::lock_conn(&self.conn)?;
        Self::index_origin_in(&conn)
    }

    pub(crate) fn index_origin_in(conn: &Connection) -> Result<IndexOrigin> {
        let owner: Option<String> = conn
            .query_row(
                "SELECT NULLIF(repo_root, '') FROM pending_state WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        type Row = (String, Option<String>, Option<String>);
        let row: Option<Row> = if Self::relation_is_table(conn, "index_origin")? {
            conn.query_row(
                "SELECT origin, repo_root, donor FROM index_origin WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
        } else {
            None
        };
        let (kind, donor) = match row {
            None => (OriginKind::Unrecorded, None),
            Some((_, named, _)) if named != owner => (OriginKind::Imported, None),
            Some((origin, _, None)) if origin == "built" => (OriginKind::Built, None),
            Some((origin, _, Some(donor))) if origin == "seeded" => {
                (OriginKind::Seeded, Some(donor))
            }
            Some(_) => (OriginKind::Imported, None),
        };
        Ok(IndexOrigin {
            kind,
            repo_root: owner,
            donor,
        })
    }

    /// Record that this store was created empty. For the creation path alone.
    pub(crate) fn record_created_empty(conn: &Connection) -> Result<()> {
        conn.execute(
            "INSERT INTO index_origin (singleton, origin) VALUES (1, 'built')",
            [],
        )?;
        Ok(())
    }

    /// Name the checkout a store created empty is for, at its first binding.
    pub(crate) fn name_the_first_checkout(conn: &Connection, root: &str) -> Result<()> {
        if Self::relation_is_table(conn, "index_origin")? {
            conn.execute(
                "UPDATE index_origin SET repo_root = ?1
                  WHERE origin = 'built' AND repo_root IS NULL",
                [root],
            )?;
        }
        Ok(())
    }

    /// Replace the record of a copied store that is being bound to `root`. Call it
    /// while the store still names the owner it was copied with.
    pub(crate) fn record_copy(conn: &Connection, from: CopiedFrom<'_>, root: &str) -> Result<()> {
        let donor = match from {
            CopiedFrom::MainCheckout { root, store } => Self::donor_built_at(conn, root, store)?,
            CopiedFrom::Elsewhere => None,
        };
        // The file's own table is not kept: its shape was chosen by whoever made it.
        conn.execute_batch("DROP TABLE IF EXISTS index_origin")?;
        conn.execute_batch(INDEX_ORIGIN_TABLE)?;
        conn.execute(
            "INSERT INTO index_origin (singleton, origin, repo_root, donor) VALUES (1, ?1, ?2, ?3)",
            params![
                if donor.is_some() {
                    "seeded"
                } else {
                    "imported"
                },
                root,
                donor
            ],
        )?;
        Ok(())
    }

    /// The resolved path of `store` if the copy in `conn` says it was built at
    /// `root`, and `store` has no second name through which it could be written.
    fn donor_built_at(conn: &Connection, root: &Path, store: &Path) -> Result<Option<String>> {
        let origin = Self::index_origin_in(conn)?;
        let root = Self::normalized_repo_root(root)?;
        if origin.kind != OriginKind::Built || origin.repo_root.as_deref() != Some(root.as_str()) {
            return Ok(None);
        }
        let (Ok(resolved), Ok(meta)) = (store.canonicalize(), store.metadata()) else {
            return Ok(None);
        };
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
            return Ok(None);
        }
        #[cfg(not(unix))]
        let _ = meta;
        Ok(resolved.to_str().map(str::to_owned))
    }
}
