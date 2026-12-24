//! QEngine's host-side model: the device registry, instances and how they
//! launch. Shared by the qengine CLI and, later, the host service.

pub mod build;
pub mod collect;
pub mod compat_record;
pub mod controls;
pub mod drive;
pub mod envelope;
pub mod envfile;
pub mod error;
pub mod ext4;
pub mod firmware;
pub mod guest;
pub mod health;
pub mod host;
pub mod hostservice;
pub mod identity;
pub mod input;
pub mod instance;
pub mod launch;
pub mod network;
pub mod probe;
pub mod process;
pub mod profile;
pub mod qmp;
pub mod registry;
pub mod remote;
pub mod restore;
pub mod screen;
pub mod screenshot;
pub mod session;
pub mod snapshot;
pub mod store;
pub mod uninstrumented;

pub use error::{Error, Result, Status};
