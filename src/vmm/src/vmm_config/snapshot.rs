// Copyright 2020 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Configurations used in the snapshotting context.

use std::path::PathBuf;

/// For crates that depend on `vmm` we export.
pub use semver::Version;
use serde::{Deserialize, Serialize};

use super::machine_config::HugePageConfig;

/// The snapshot type options that are available when
/// creating a new snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub enum SnapshotType {
    /// Diff snapshot.
    Diff,
    /// Full snapshot.
    #[default]
    Full,
    /// Incremental snapshot via the cumulative pagemap-anon ledger: writes
    /// every CoW anonymous (guest-written) page into the existing base
    /// memory file. The base must be pre-created by the caller (typically a
    /// reflink clone of the restore memory file); FC reports an explicit
    /// error instead of silently writing a wrong file when it is missing.
    Incremental,
    /// Incremental snapshot via the soft-dirty (pagemap bit 55) window
    /// ledger: writes only pages written since the previous successful
    /// snapshot of this VM. The first snapshot of this type writes the
    /// cumulative anon baseline and arms the ledger; the base file contract
    /// is the same as for `Incremental`.
    SoftDirty,
}

/// Specifies the method through which guest memory will get populated when
/// resuming from a snapshot:
/// 1) A file that contains the guest memory to be loaded,
/// 2) An UDS where a custom page-fault handler process is listening for the UFFD set up by
///    Firecracker to handle its guest memory page faults.
#[derive(Debug, PartialEq, Eq, Deserialize)]
pub enum MemBackendType {
    /// Guest memory contents will be loaded from a file.
    File,
    /// Reflink-clone `source_path` to `backend_path`, then map only the
    /// new live-memory file writable and shared.
    SharedFile,
    /// Guest memory will be served through UFFD by a separate process.
    Uffd,
}

/// Stores the configuration that will be used for creating a snapshot.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSnapshotParams {
    /// This marks the type of snapshot we want to create.
    /// The default value is `Full`, which means a full snapshot.
    #[serde(default = "SnapshotType::default")]
    pub snapshot_type: SnapshotType,
    /// Path to the file that will contain the microVM state.
    pub snapshot_path: PathBuf,
    /// Path to the file that will contain the guest memory. Required unless
    /// `state_only` is true; the API layer rejects the combination of a
    /// missing path and `state_only=false` so an accidentally omitted field
    /// cannot produce a successful but incomplete artifact.
    pub mem_file_path: Option<PathBuf>,
    /// When true, only the microVM state is saved and memory dumping is
    /// fully delegated to the caller; `mem_file_path` must be omitted and
    /// `snapshot_type` must be `Full` (no memory write or ledger transition
    /// happens). Explicit opt-in: the default (false) preserves the upstream
    /// contract that a create request always writes the memory file.
    #[serde(default)]
    pub state_only: bool,
    /// When true, defer sync of state and memory to the caller. For sealed
    /// drives the caller must run the matching checkpoint helper's finish
    /// step to sync the original writers. The default (false) preserves the
    /// upstream contract that a successful create request left the files
    /// durably written.
    #[serde(default)]
    pub deferred_sync: bool,
    /// Path where virtiofsd writes its migration sidecar. Required when
    /// the microVM has a virtio-fs device.
    pub fs_state_path: Option<PathBuf>,
    /// Whether to fsync the snapshot state and guest memory files.
    /// Activated virtio-block devices are always fsync'd, independently of this.
    #[serde(default = "default_sync_snapshot_files")]
    pub sync_snapshot_files: bool,
}

impl CreateSnapshotParams {
    /// Honor upstream sync control and the legacy AKernel opt-out.
    /// Either opt-out defers state and memory. Sealed snapshots keep the
    /// filesystem sidecar synchronous. Block flushes remain mandatory.
    pub fn defer_snapshot_sync(&self) -> bool {
        self.deferred_sync || !self.sync_snapshot_files
    }
}

/// Default value for [CreateSnapshotParams::sync_snapshot_files].
fn default_sync_snapshot_files() -> bool {
    true
}

/// Allows for changing the mapping between tap devices and host devices
/// during snapshot restore
#[derive(Debug, PartialEq, Eq, Deserialize)]
pub struct NetworkOverride {
    /// The index of the interface to modify
    pub iface_id: String,
    /// The new name of the interface to be assigned
    pub host_dev_name: String,
}

/// Allows for changing the host UDS of the vsock backend during snapshot restore
#[derive(Debug, PartialEq, Eq, Deserialize)]
pub struct VsockOverride {
    /// The path to the UDS that will be used for the vsock interface
    pub uds_path: String,
}

/// Selects the huge-page configuration to use when loading a snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub enum SnapshotLoadHugePageConfig {
    /// Reuse the huge-page configuration serialized in the snapshot.
    #[default]
    Snapshot,
    /// Use the host's default memory-mapping behavior.
    None,
    /// Advise the kernel to use transparent huge pages for guest memory.
    Transparent,
    /// Back guest memory by 2 MiB hugetlbfs pages.
    #[serde(rename = "2M")]
    Hugetlbfs2M,
}

impl SnapshotLoadHugePageConfig {
    /// Resolves the configuration against the value serialized in the snapshot.
    pub fn resolve(self, snapshot: HugePageConfig) -> HugePageConfig {
        match self {
            Self::Snapshot => snapshot,
            Self::None => HugePageConfig::None,
            Self::Transparent => HugePageConfig::Transparent,
            Self::Hugetlbfs2M => HugePageConfig::Hugetlbfs2M,
        }
    }
}

/// Reconnects a restored virtio-fs device to a replacement virtiofsd.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FsOverride {
    /// Identifier of the snapshotted filesystem device.
    pub fs_id: String,
    /// New vhost-user socket path.
    pub socket_path: String,
    /// Path to the virtiofsd migration-state sidecar.
    pub state_path: PathBuf,
}

/// Stores the configuration that will be used for loading a snapshot.
#[derive(Debug, PartialEq, Eq)]
pub struct LoadSnapshotParams {
    /// Path to the file that contains the microVM state to be loaded.
    pub snapshot_path: PathBuf,
    /// Specifies guest memory backend configuration.
    pub mem_backend: MemBackendConfig,
    /// Whether KVM dirty page tracking should be enabled, to space optimization
    /// of differential snapshots.
    pub track_dirty_pages: bool,
    /// When set to true, the vm is also resumed if the snapshot load
    /// is successful.
    pub resume_vm: bool,
    /// The network devices to override on load.
    pub network_overrides: Vec<NetworkOverride>,
    /// When set, the vsock backend UDS path will be overridden
    pub vsock_override: Option<VsockOverride>,
    /// Virtio-fs socket and backend-state override.
    pub fs_override: Option<FsOverride>,
    /// [x86_64 only] When set to true, passes `KVM_CLOCK_REALTIME` to `KVM_SET_CLOCK` on restore,
    /// advancing kvmclock by the wall-clock time elapsed since the snapshot was taken. When false
    /// (default), kvmclock resumes from where it was at snapshot time.
    pub clock_realtime: bool,
    /// Selects the huge-page configuration to use for the restored microVM.
    pub huge_pages: SnapshotLoadHugePageConfig,
}

/// Stores the configuration for loading a snapshot that is provided by the user.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoadSnapshotConfig {
    /// Path to the file that contains the microVM state to be loaded.
    pub snapshot_path: PathBuf,
    /// Path to the file that contains the guest memory to be loaded. To be used only if
    /// `mem_backend` is not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_file_path: Option<PathBuf>,
    /// Guest memory backend configuration. Is not to be used in conjunction with `mem_file_path`.
    /// None value is allowed only if `mem_file_path` is present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_backend: Option<MemBackendConfig>,
    /// Whether or not to enable KVM dirty page tracking.
    #[serde(default)]
    #[deprecated]
    pub enable_diff_snapshots: bool,
    /// Whether KVM dirty page tracking should be enabled.
    #[serde(default)]
    pub track_dirty_pages: bool,
    /// Whether or not to resume the vm post snapshot load.
    #[serde(default)]
    pub resume_vm: bool,
    /// The network devices to override on load.
    #[serde(default)]
    pub network_overrides: Vec<NetworkOverride>,
    /// Whether or not to override the vsock backend UDS path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vsock_override: Option<VsockOverride>,
    /// Virtio-fs socket and backend-state override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fs_override: Option<FsOverride>,
    /// [x86_64 only] When set to true, passes `KVM_CLOCK_REALTIME` to `KVM_SET_CLOCK` on restore.
    #[serde(default)]
    pub clock_realtime: bool,
    /// Selects the huge-page configuration to use for the restored microVM.
    #[serde(default)]
    pub huge_pages: SnapshotLoadHugePageConfig,
}

/// Stores the configuration used for managing snapshot memory.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemBackendConfig {
    /// Path to the backend used to handle the guest memory.
    pub backend_path: PathBuf,
    /// Specifies the guest memory backend type.
    pub backend_type: MemBackendType,
    /// Immutable checkpoint memory source. Required only for SharedFile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<PathBuf>,
}

/// The microVM state options.
#[derive(Debug, Deserialize, Serialize)]
pub enum VmState {
    /// The microVM is paused, which means that we can create a snapshot of it.
    Paused,
    /// The microVM is resumed; this state should be set after we load a snapshot.
    Resumed,
}

/// Keeps the microVM state necessary in the snapshotting context.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Vm {
    /// The microVM state, which can be `paused` or `resumed`.
    pub state: VmState,
}

#[cfg(test)]
mod sync_compatibility_tests {
    use super::CreateSnapshotParams;

    #[test]
    fn snapshot_durability_defaults_and_explicit_opt_outs() {
        for (fields, deferred) in [
            ("", false),
            (r#", "sync_snapshot_files": true"#, false),
            (r#", "sync_snapshot_files": false"#, true),
            (r#", "deferred_sync": true"#, true),
            (
                r#", "deferred_sync": true, "sync_snapshot_files": true"#,
                true,
            ),
            (
                r#", "deferred_sync": false, "sync_snapshot_files": false"#,
                true,
            ),
        ] {
            let request =
                format!(r#"{{"snapshot_path": "state", "mem_file_path": "memory"{fields}}}"#);
            let params: CreateSnapshotParams = serde_json::from_str(&request).unwrap();
            assert_eq!(params.defer_snapshot_sync(), deferred, "{request}");
        }
    }
}
