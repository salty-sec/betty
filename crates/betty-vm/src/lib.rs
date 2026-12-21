//! Throwaway Ubuntu virtual machines, run with QEMU directly (no libvirt), and the tools that use them: `vm`,
//! `vm_get`, `vm_run` and `vm_internet`.
//!
//! Installs and system changes are safest made somewhere that can be thrown away. A VM here is an Ubuntu 24.04
//! cloud image with a thin disk layered over it, set up at first boot by a cloud-init seed this crate writes itself,
//! reached only over SSH on a port of the host's loopback address, and cut off from the internet until the internet
//! switch is turned on. Snapshots save a VM (running programs included, when it is running) so a change can be
//! undone.
//!
//! A tour:
//!
//! - [`vms`]: where VMs are kept and everything done to them ([`Vms`], [`VmConfig`]);
//! - [`mod@tools`]: the four tools ([`tools()`](fn@tools));
//! - [`qemu`]: QEMU's command line, starting it, finding a running VM, and `qemu-img`;
//! - [`qmp`]: the client for QEMU's control socket;
//! - [`ssh`]: running commands and copying files over SSH, with the system's `ssh`;
//! - [`seed`] and [`iso`]: the cloud-init seed and the small ISO 9660 writer that packs it;
//! - [`image`]: downloading and checking the base image.
//!
//! The user-facing description is `docs/vms.md`.

pub mod image;
pub mod iso;
pub mod qemu;
pub mod qmp;
pub mod seed;
pub mod ssh;
pub mod tools;
pub mod vms;

pub use tools::tools;
pub use vms::{VmConfig, Vms};
