use crate::error::{Error, Result};
use std::fs::{File, OpenOptions};
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;

/// Advisory lock on a file; released on drop.
pub struct FileLease(#[allow(dead_code)] File);

impl FileLease {
    pub fn acquire(path: &Path, shared: bool) -> Result<Self> {
        crate::fs::reject_links(path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let result = if shared {
            file.try_lock_shared()
        } else {
            file.try_lock()
        };
        result.map_err(|_| {
            Error::invalid(
                "Another operation owns this library or profile. Wait for it to finish before retrying.",
            )
        })?;
        Ok(Self(file))
    }
}

pub struct PortLease {
    #[allow(dead_code)]
    lease: FileLease,
    pub port: u16,
}

impl PortLease {
    pub fn acquire(directory: &Path, requested: Option<u16>) -> Result<Self> {
        if requested == Some(0) {
            return Err(Error::invalid("MCP port must be between 1 and 65535."));
        }
        crate::fs::reject_links(directory)?;
        std::fs::create_dir_all(directory)?;
        let ports = match requested {
            Some(port) => port..=port,
            None => 8922..=9021,
        };
        for port in ports {
            let lease = match FileLease::acquire(&directory.join(format!("{port}.lock")), false) {
                Ok(lease) => lease,
                Err(Error::Invalid(_)) => continue,
                Err(error) => return Err(error),
            };
            // The lease serializes manager launches until the game exits. The bind probe
            // also excludes listeners started outside this manager.
            if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
                return Ok(Self { lease, port });
            }
        }
        Err(Error::Io(std::io::Error::other(
            "No available MCP port in the requested range.",
        )))
    }
}
