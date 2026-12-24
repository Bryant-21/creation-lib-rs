#[path = "nexus_support/mod.rs"]
mod support;

use mod_manager::error::Result;
use mod_manager::nexus_auth::{CredentialStore, Credentials, authenticate};
use mod_manager::op::CancelToken;
use std::cell::RefCell;
use support::{Fake, nexus, status};

struct Store(RefCell<String>);

impl Store {
    fn new(key: &str) -> Self {
        Self(RefCell::new(key.into()))
    }
}

impl Credentials for Store {
    fn read(&self) -> Result<String> {
        Ok(self.0.borrow().clone())
    }

    fn write(&self, key: &str) -> Result<()> {
        *self.0.borrow_mut() = key.into();
        Ok(())
    }

    fn delete(&self) -> Result<()> {
        self.0.borrow_mut().clear();
        Ok(())
    }
}

#[cfg(windows)]
#[test]
fn windows_credentials_roundtrip_uses_only_a_disposable_owned_target() {
    let store = CredentialStore::new(&format!("ModBox21/Nexus/test-{}", uuid::Uuid::new_v4().simple()));
    struct Cleanup<'a>(&'a CredentialStore);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = self.0.delete();
        }
    }
    let _cleanup = Cleanup(&store);
    assert_eq!(store.read().unwrap(), "");
    store.write("generated-disposable-credential").unwrap();
    assert_eq!(store.read().unwrap(), "generated-disposable-credential");
    store.delete().unwrap();
    assert_eq!(store.read().unwrap(), "");
    assert!(store.write("bad\nkey").is_err());
}

#[test]
fn credential_targets_are_confined_to_the_nexus_namespace() {
    for target in ["Other/account", "ModBox21/Nexus", &format!("ModBox21/Nexus/{}", "x".repeat(200))] {
        let store = CredentialStore::new(target);
        assert!(store.read().is_err() && store.delete().is_err(), "{target}");
    }
}

fn factory(fake: &Fake) -> impl Fn(&str) -> Result<mod_manager::nexus::NexusClient> + '_ {
    |key| Ok(fake.client(key))
}

#[test]
fn validate_before_persist_and_restore_without_key_in_result() {
    let fake = nexus(b"", false);
    let store = Store::new("");
    let client = authenticate("fixture-key", true, &store, &factory(&fake), &CancelToken::new()).unwrap();
    assert_eq!(*store.0.borrow(), "fixture-key");
    assert_eq!(client.user.as_ref().unwrap().user_id, 42);
    let restored = authenticate("", false, &store, &factory(&fake), &CancelToken::new()).unwrap();
    assert_eq!(restored.user, client.user);
    assert!(!format!("{:?}", restored.user).contains("fixture-key"));
}

#[test]
fn bad_login_and_cancel_preserve_the_previous_saved_credential() {
    let store = Store::new("previous");
    let unauthorized = Fake::new(|_| status(401, &[]));
    assert!(authenticate("bad", true, &store, &factory(&unauthorized), &CancelToken::new()).is_err());
    assert_eq!(*store.0.borrow(), "previous");

    let cancel = CancelToken::new();
    let cancelling = {
        let cancel = cancel.clone();
        let inner = nexus(b"", false);
        Fake::new(move |request| {
            let response = inner_send(&inner, request);
            cancel.cancel();
            response
        })
    };
    let error = authenticate("new", true, &store, &factory(&cancelling), &cancel).err().unwrap();
    assert!(error.is_cancelled());
    assert_eq!(*store.0.borrow(), "previous");
}

fn inner_send(fake: &Fake, request: &mod_manager::nexus_transport::NexusRequest) -> Result<mod_manager::nexus_transport::NexusResponse> {
    use mod_manager::nexus_transport::NexusTransport;
    fake.send(request.clone())
}
