use crate::error::{Error, Result};
use crate::nexus::NexusClient;
use crate::op::CancelToken;

pub const DEFAULT_TARGET: &str = "ModBox21/Nexus/account";

/// The saved Nexus key. `CredentialStore` is the Windows one; tests pass their own.
pub trait Credentials {
    fn read(&self) -> Result<String>;
    fn write(&self, key: &str) -> Result<()>;
    fn delete(&self) -> Result<()>;
}

pub struct CredentialStore {
    target: String,
}

impl Default for CredentialStore {
    fn default() -> Self {
        Self::new(DEFAULT_TARGET)
    }
}

impl CredentialStore {
    pub fn new(target: &str) -> Self {
        Self {
            target: target.into(),
        }
    }

    pub fn delete(&self) -> Result<()> {
        credential("delete", &self.target, "").map(drop)
    }
}

impl Credentials for CredentialStore {
    fn read(&self) -> Result<String> {
        credential("read", &self.target, "")
    }

    fn write(&self, key: &str) -> Result<()> {
        credential("write", &self.target, key).map(drop)
    }

    fn delete(&self) -> Result<()> {
        CredentialStore::delete(self)
    }
}

fn credential(action: &str, target: &str, secret: &str) -> Result<String> {
    if !target.starts_with("ModBox21/Nexus/") || target.len() > 200 || target.contains('\0') {
        return Err(Error::invalid("Invalid ModBox21 credential target."));
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{ERROR_NOT_FOUND, GetLastError},
            Security::Credentials::*,
        };
        let mut target: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
        match action {
            "read" => unsafe {
                let mut credential = std::ptr::null_mut();
                if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) == 0 {
                    return if GetLastError() == ERROR_NOT_FOUND {
                        Ok(String::new())
                    } else {
                        Err(Error::invalid(
                            "Windows Credential Manager could not read the Nexus credential.",
                        ))
                    };
                }
                let result = if (*credential).CredentialBlobSize > 4096 {
                    Err(Error::invalid(
                        "Stored Nexus credential exceeds the supported limit.",
                    ))
                } else if (*credential).CredentialBlobSize == 0 {
                    Ok(String::new())
                } else {
                    String::from_utf8(
                        std::slice::from_raw_parts(
                            (*credential).CredentialBlob,
                            (*credential).CredentialBlobSize as usize,
                        )
                        .to_vec(),
                    )
                    .map_err(|_| Error::invalid("Stored Nexus credential is invalid."))
                };
                CredFree(credential.cast());
                result
            },
            "write" => {
                if secret.is_empty() || secret.len() > 4096 || secret.chars().any(char::is_control)
                {
                    return Err(Error::invalid(
                        "Nexus key must contain 1–4,096 characters without control characters.",
                    ));
                }
                let credential = CREDENTIALW {
                    Type: CRED_TYPE_GENERIC,
                    TargetName: target.as_mut_ptr(),
                    CredentialBlobSize: secret.len() as u32,
                    CredentialBlob: secret.as_ptr() as *mut u8,
                    Persist: CRED_PERSIST_LOCAL_MACHINE,
                    ..Default::default()
                };
                if unsafe { CredWriteW(&credential, 0) } == 0 {
                    return Err(Error::invalid(
                        "Windows Credential Manager could not save the Nexus credential.",
                    ));
                }
                Ok(String::new())
            }
            "delete" => {
                if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0
                    && unsafe { GetLastError() } != ERROR_NOT_FOUND
                {
                    return Err(Error::invalid(
                        "Windows Credential Manager could not remove the Nexus credential.",
                    ));
                }
                Ok(String::new())
            }
            _ => Err(Error::invalid("Unknown credential operation.")),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = secret;
        if action == "read" {
            Ok(String::new())
        } else {
            Err(Error::invalid(
                "Persistent Nexus credentials require Windows Credential Manager.",
            ))
        }
    }
}

/// Connects with `api_key` (or the saved key when empty) and saves the key only after the
/// account validated and the operation was not cancelled. A failed attempt forgets the key.
pub fn authenticate(
    api_key: &str,
    remember: bool,
    store: &dyn Credentials,
    factory: &dyn Fn(&str) -> Result<NexusClient>,
    cancel: &CancelToken,
) -> Result<NexusClient> {
    cancel.check()?;
    let key = if api_key.is_empty() {
        store.read()?
    } else {
        api_key.to_owned()
    };
    if key.is_empty() {
        return Err(Error::invalid(
            "No saved Nexus credential. Sign in with a personal API key first.",
        ));
    }
    let mut client = factory(&key)?;
    let result = (|| {
        client.connect()?;
        cancel.check()?;
        if remember {
            store.write(client.api_key())?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(client),
        Err(error) => {
            client.forget();
            Err(error)
        }
    }
}
