//! The cloud-init seed: the three small files that tell a fresh Ubuntu cloud image who it is, who may log in and how
//! to set up its network, packed on a disc labelled `CIDATA` (cloud-init's NoCloud source).
//!
//! What the seed sets up:
//!
//! - one account, [`USER`], that logs in only with the host's key (no password at all) and may use `sudo` without
//!   one, because the VM is a throwaway and commands in it should be able to install anything;
//! - the VM's SSH host key, made on the host beforehand, so the host can check it is talking to this VM from the
//!   very first connection instead of trusting whatever answers;
//! - the host name, the same as the VM's name;
//! - two network cards, matched by the MAC addresses QEMU gives them (see [`crate::qemu`]): the first only carries
//!   SSH from the host, so it takes an address but no routes and no DNS servers; the second is the way out to the
//!   internet, the only default route, and is optional, because its cable starts unplugged and boot mustn't wait for
//!   it.

use crate::iso;

/// The account commands run as inside the VM.
pub const USER: &str = "user";
/// The MAC address of the card that carries SSH from the host.
pub const SSH_MAC: &str = "52:54:00:00:00:01";
/// The MAC address of the card that reaches the internet when the switch is on.
pub const NET_MAC: &str = "52:54:00:00:00:02";

/// What goes into one VM's seed.
pub struct Seed<'a> {
    /// The VM's name, used as its host name.
    pub name: &'a str,
    /// Different for every VM ever made, so cloud-init treats a new VM of an old name as new.
    pub instance_id: &'a str,
    /// The public key the host logs in with (one line, `ssh-ed25519 ...`).
    pub authorized_key: &'a str,
    /// The VM's own SSH host key: the private key file's text and the public key line.
    pub host_private: &'a str,
    pub host_public: &'a str,
}

impl Seed<'_> {
    pub fn user_data(&self) -> String {
        let private = self
            .host_private
            .trim_end()
            .lines()
            .map(|l| format!("    {l}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "#cloud-config\n\
             hostname: {name}\n\
             manage_etc_hosts: true\n\
             users:\n  \
               - name: {user}\n    \
                 gecos: VM user\n    \
                 shell: /bin/bash\n    \
                 sudo: \"ALL=(ALL) NOPASSWD:ALL\"\n    \
                 lock_passwd: true\n    \
                 ssh_authorized_keys:\n      \
                   - {key}\n\
             disable_root: true\n\
             ssh_pwauth: false\n\
             ssh_deletekeys: true\n\
             ssh_keys:\n  \
               ed25519_private: |\n\
             {private}\n  \
               ed25519_public: {public}\n",
            name = self.name,
            user = USER,
            key = self.authorized_key.trim(),
            public = self.host_public.trim(),
        )
    }

    pub fn meta_data(&self) -> String {
        format!("instance-id: {}\nlocal-hostname: {}\n", self.instance_id, self.name)
    }

    pub fn network_config(&self) -> String {
        format!(
            "version: 2\n\
             ethernets:\n  \
               ssh0:\n    \
                 match:\n      \
                   macaddress: \"{SSH_MAC}\"\n    \
                 dhcp4: true\n    \
                 dhcp4-overrides:\n      \
                   use-routes: false\n      \
                   use-dns: false\n    \
                 dhcp6: false\n  \
               net0:\n    \
                 match:\n      \
                   macaddress: \"{NET_MAC}\"\n    \
                 dhcp4: true\n    \
                 dhcp6: false\n    \
                 optional: true\n"
        )
    }

    /// The seed disc's image.
    pub fn iso(&self) -> Vec<u8> {
        let user_data = self.user_data();
        let meta_data = self.meta_data();
        let network = self.network_config();
        iso::build(
            "CIDATA",
            &[
                iso::IsoFile {
                    name: "user-data",
                    data: user_data.as_bytes(),
                },
                iso::IsoFile {
                    name: "meta-data",
                    data: meta_data.as_bytes(),
                },
                iso::IsoFile {
                    name: "network-config",
                    data: network.as_bytes(),
                },
            ],
            iso::Stamp::now(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed() -> Seed<'static> {
        Seed {
            name: "box1",
            instance_id: "box1-123",
            authorized_key: "ssh-ed25519 AAAAhostkey host\n",
            host_private: "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\ndef\n-----END OPENSSH PRIVATE KEY-----\n",
            host_public: "ssh-ed25519 AAAAvmkey box1\n",
        }
    }

    #[test]
    fn user_data_sets_up_a_key_only_account_with_sudo() {
        let u = seed().user_data();
        assert!(u.starts_with("#cloud-config\n"));
        assert!(u.contains("hostname: box1\n"));
        assert!(u.contains("  - name: user\n"));
        assert!(u.contains("    lock_passwd: true\n"));
        assert!(u.contains("      - ssh-ed25519 AAAAhostkey host\n"));
        assert!(u.contains("ssh_pwauth: false\n"));
        assert!(u.contains("    sudo: \"ALL=(ALL) NOPASSWD:ALL\"\n"));
        // The host key is indented under its block scalar, every line of it.
        assert!(u.contains(
            "  ed25519_private: |\n    -----BEGIN OPENSSH PRIVATE KEY-----\n    abc\n    def\n    -----END OPENSSH PRIVATE KEY-----\n  ed25519_public: ssh-ed25519 AAAAvmkey box1\n"
        ));
    }

    #[test]
    fn the_network_has_one_default_route_through_the_switched_card() {
        let n = seed().network_config();
        let ssh = n.split("net0:").next().unwrap();
        assert!(ssh.contains(SSH_MAC) && ssh.contains("use-routes: false") && ssh.contains("use-dns: false"));
        let net = n.split("net0:").nth(1).unwrap();
        assert!(net.contains(NET_MAC) && net.contains("optional: true"));
        assert!(!net.contains("use-routes"));
    }

    #[test]
    fn meta_data_names_the_instance() {
        assert_eq!(seed().meta_data(), "instance-id: box1-123\nlocal-hostname: box1\n");
    }
}
