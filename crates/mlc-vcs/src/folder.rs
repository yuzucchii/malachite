//! The folder where a person works: what Malachite last took from it.

use crate::MAIN_BRANCH;
use crate::error::Result;
use crate::repo::Repo;
use mlc_protocol::{Author, ChangesetId};

/// The person's own line of work: its head is the project's folder as last committed.
pub const PERSON_BRANCH: &str = "human";

impl Repo {
    /// The project's folder as it was last taken over, NULL if it never was. A project from
    /// before [`PERSON_BRANCH`] existed has no other record than the import that made it: the
    /// oldest change on `main`'s own line, by the system.
    pub fn folder_as_taken(&self) -> Result<ChangesetId> {
        if self.has_branch(PERSON_BRANCH) {
            return self.head(PERSON_BRANCH);
        }
        let first = self.first_change()?;
        let imported = first != ChangesetId::NULL && self.load_changeset(&first)?.author() == Author::System;
        Ok(if imported { first } else { ChangesetId::NULL })
    }

    /// The oldest change on `main`'s own line, NULL if it has none.
    pub(crate) fn first_change(&self) -> Result<ChangesetId> {
        let mut first = if self.has_branch(MAIN_BRANCH) { self.head(MAIN_BRANCH)? } else { ChangesetId::NULL };
        while first != ChangesetId::NULL
            && let Some(parent) = self.load_changeset(&first)?.parents.first()
        {
            first = *parent;
        }
        Ok(first)
    }
}
