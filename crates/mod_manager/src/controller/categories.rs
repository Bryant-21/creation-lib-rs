use super::Controller;
use super::scoped::atomically;
use crate::categories::{self, Category};
use crate::conflicts::{Provider, rows_signature};
use crate::error::{Error, Result};
use crate::{file_actions, nexus_categories};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CategoryEdit {
    /// `nexus_id` 0 leaves the category unmapped.
    Save { name: String, nexus_id: i64 },
    Rename { name: String, replacement: String },
    Remove { name: String },
}

const OPEN: &str = "Open a local library first.";

impl Controller {
    fn category_library(&self) -> Result<crate::library_runtime::Library> {
        self.require_library(OPEN)
    }

    fn adopt_categories(&mut self, (categories, token): (Vec<Category>, String), status: &str) {
        self.state.categories = categories;
        self.state.category_token = token;
        self.state.status = status.into();
    }

    /// Fetches (or re-reads) the Nexus category hierarchy and folds it into the local taxonomy.
    pub fn import_nexus_categories(&mut self, refresh: bool) -> Result<()> {
        let library = self.category_library()?;
        let client = self.state.nexus.nexus_client.as_ref().map(|c| c.for_transfer());
        let game = self.state.nexus.nexus_game.clone();
        self.submit(
            "Importing Nexus category catalog",
            false,
            move |op| {
                library.runtime_write_guard()?;
                atomically(&library, |c| {
                    nexus_categories::nexus_catalog(c, client.as_ref(), &game, refresh, true, op)
                })?;
                library.db(|db| categories::inventory(db.conn()))
            },
            |c, inventory| {
                c.refresh()?;
                c.adopt_categories(
                    inventory,
                    "Imported the Nexus category hierarchy; local categories and assignments were preserved.",
                );
                Ok(())
            },
        )
    }

    pub fn inspect_categories(&mut self) -> Result<()> {
        let library = self.category_library()?;
        self.submit(
            "Reading library category taxonomy",
            false,
            move |_| library.db(|db| categories::inventory(db.conn())),
            |c, inventory| {
                c.adopt_categories(inventory, "Read local categories and shared mod assignments.");
                Ok(())
            },
        )
    }

    pub fn edit_category(&mut self, edit: CategoryEdit) -> Result<()> {
        let library = self.category_library()?;
        let expected = self.state.category_token.clone();
        self.submit(
            "Updating local category taxonomy",
            false,
            move |op| {
                atomically(&library, |c| match &edit {
                    CategoryEdit::Save { name, nexus_id } => {
                        categories::save(c, name, &json!(nexus_id), op)
                    }
                    CategoryEdit::Rename { name, replacement } => {
                        categories::rename(c, name, replacement, &expected, op)
                    }
                    CategoryEdit::Remove { name } => categories::remove(c, name, &expected, op),
                })?;
                library.db(|db| categories::inventory(db.conn()))
            },
            |c, inventory| {
                c.refresh()?;
                c.adopt_categories(
                    inventory,
                    "Saved local taxonomy. Mod category names are shared across local profiles.",
                );
                Ok(())
            },
        )
    }

    /// `category` is one name or a list of names; the first is the primary.
    pub fn assign_category(&mut self, mod_ids: Vec<String>, category: Value) -> Result<()> {
        let library = self.category_library()?;
        let profile = self.state.profile_id.clone();
        self.submit(
            "Assigning shared mod categories",
            false,
            move |op| {
                atomically(&library, |c| categories::assign(c, &profile, mod_ids, category, op))
            },
            |c, ()| c.finish(true, "Updated shared mod categories across local profiles."),
        )
    }

    /// Hides or unhides one file (or, with `parent`, its parent folder) of an owned mod, keeping
    /// the previous content in recovery history.
    pub fn toggle_owned_hidden(&mut self, provider: Provider, parent: bool) -> Result<()> {
        let library = self.category_library()?;
        let profile = self.state.profile_id.clone();
        let owned = self
            .state
            .rows_by_id
            .get(&provider.mod_id)
            .is_some_and(|&row| self.state.rows[row].kind == "owned");
        let Some(index) = self
            .state
            .indexes
            .file_index
            .clone()
            .filter(|index| owned && index.profile_id == profile)
        else {
            return Err(Error::invalid("Refresh and select a file from a manager-owned mod first."));
        };
        if index.signature != rows_signature(&library.rows(&profile)?) {
            return Err(Error::invalid(
                "Profile changed after file inspection. Refresh before changing hidden content.",
            ));
        }
        self.submit(
            "Changing owned hidden content with full backup",
            false,
            move |op| {
                if parent {
                    file_actions::toggle_parent_hidden(&library, &provider, op)
                } else {
                    file_actions::toggle_hidden(&library, &provider, op)
                }
            },
            |c, hidden| {
                c.finish(
                    true,
                    format!(
                        "Saved hidden state as {hidden}. Full previous owned content remains in recovery history. Refresh Files to inspect the result."
                    ),
                )
            },
        )
    }
}
