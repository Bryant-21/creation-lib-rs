use super::Controller;
use crate::error::{Error, Result};
use crate::library_runtime::Library;
use crate::library_view::TargetState;
use crate::plugin_inventory::Scope;
use rusqlite::Connection;
use std::fmt::Display;

/// The library as an action sees it, owned so it can move to the worker (`Scope` borrows).
#[derive(Clone)]
pub(super) struct Owned {
    pub library: Library,
    pub target: Option<TargetState>,
}

impl Owned {
    pub fn scope(&self) -> Scope<'_> {
        Scope {
            library: &self.library,
            target: self.target.clone(),
            snapshot: None,
        }
    }

    /// The library with the launch target's state folder and id (itself when no
    /// target is selected).
    pub fn context(&self) -> Library {
        match &self.target {
            Some(target) => self.library.target_scope(target),
            None => self.library.clone(),
        }
    }

    pub fn same_as(&self, other: &Owned) -> bool {
        self.library.root() == other.library.root()
            && self.library.id() == other.library.id()
            && self.target == other.target
    }
}

impl Controller {
    /// The open library, else the error wording for an action that needs one.
    pub(super) fn require_library(&self, message: &str) -> Result<Library> {
        self.library.clone().ok_or_else(|| Error::invalid(message))
    }

    pub(super) fn owned_context(&self, message: &str) -> Result<Owned> {
        self.scope()
            .map(|scope| Owned {
                library: scope.library.clone(),
                target: scope.target,
            })
            .ok_or_else(|| Error::invalid(message))
    }

    pub(super) fn owned_saves(&self, message: &str) -> Result<Owned> {
        self.save_scope()
            .map(|scope| Owned {
                library: scope.library.clone(),
                target: scope.target,
            })
            .ok_or_else(|| Error::invalid(message))
    }

    /// Ends an action: refreshes when the action changed the library, then reports `status`.
    pub(super) fn finish(&mut self, refresh: bool, status: impl Into<String>) -> Result<()> {
        if refresh {
            self.refresh()?;
        }
        self.state.status = status.into();
        Ok(())
    }
}

/// Runs `body` on a plain connection and commits (or rolls back) whatever transaction it opened:
/// the native writers `BEGIN IMMEDIATE` themselves and leave the commit to the caller.
pub fn atomically<T>(
    library: &Library,
    body: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    library.db(|db| {
        let connection = db.conn();
        let result = body(connection);
        if !connection.is_autocommit() {
            if result.is_ok() {
                connection.execute_batch("COMMIT")?;
            } else {
                let _ = connection.execute_batch("ROLLBACK");
            }
        }
        result
    })
}

/// `format(n, ",")`.
pub(super) fn grouped(value: impl Display) -> String {
    let digits = value.to_string();
    let (sign, digits) = digits.strip_prefix('-').map_or(("", digits.as_str()), |d| ("-", d));
    let mut text = String::new();
    for (index, c) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            text.push(',');
        }
        text.push(c);
    }
    format!("{sign}{text}")
}

/// Insertion-ordered cache: remembering a key makes it the newest and evicts the oldest past
/// `capacity`. The UI keeps explicit reads here, never payload copies.
#[derive(Debug)]
pub struct Recent<V>(Vec<(String, V)>);

impl<V> Default for Recent<V> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<V> Recent<V> {
    pub fn get(&self, key: &str) -> Option<&V> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(k, _)| k.as_str())
    }

    pub fn remove(&mut self, key: &str) -> Option<V> {
        let index = self.0.iter().position(|(k, _)| k == key)?;
        Some(self.0.remove(index).1)
    }

    /// The keys that were evicted to make room.
    pub fn remember(&mut self, key: &str, value: V, capacity: usize) -> Vec<String> {
        self.remove(key);
        self.0.push((key.into(), value));
        let excess = self.0.len().saturating_sub(capacity);
        self.0.drain(..excess).map(|(k, _)| k).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_evicts_the_oldest_and_refreshes_repeats() {
        let mut cache = Recent::default();
        for key in ["a", "b", "c"] {
            assert!(cache.remember(key, 1, 3).is_empty());
        }
        assert_eq!(cache.remember("a", 2, 3), Vec::<String>::new());
        assert_eq!(cache.remember("d", 3, 3), vec!["b".to_string()]);
        assert_eq!(cache.keys().collect::<Vec<_>>(), ["c", "a", "d"]);
        assert_eq!(cache.get("a"), Some(&2));
    }
}
