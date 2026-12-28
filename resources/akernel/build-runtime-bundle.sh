#!/usr/bin/env bash
# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0

set -Eeuo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
VERSIONS_FILE="${AKERNEL_RUNTIME_VERSIONS_FILE:-${SCRIPT_DIR}/runtime-versions.env}"
KERNEL_FRAGMENT="${SCRIPT_DIR}/kernel/akernel.config"
kernel_profile="${AKERNEL_KERNEL_PROFILE:-kvm}"

log() {
    printf '[akernel-bundle] %s\n' "$*"
}

fail() {
    printf '[akernel-bundle][error] %s\n' "$*" >&2
    exit 1
}

release_tag="${1:-}"
output_dir="${2:-}"

[[ "${release_tag}" =~ ^v[0-9]+\.[0-9]+\.[0-9]+-akernel\.[0-9]+$ ]] ||
    fail "release tag must match vX.Y.Z-akernel.N"
[ -n "${output_dir}" ] || fail "output directory is required"
output_dir="$(realpath -m -- "${output_dir}")"
[ ! -e "${output_dir}" ] ||
    fail "output directory already exists: ${output_dir}"
[ -f "${VERSIONS_FILE}" ] ||
    fail "missing runtime versions file: ${VERSIONS_FILE}"

# shellcheck source=runtime-versions.env
source "${VERSIONS_FILE}"

case "${kernel_profile}" in
    kvm)
        kernel_repository="https://github.com/amazonlinux/linux"
        base_config_path="resources/guest_configs/microvm-kernel-ci-x86_64-${GUEST_KERNEL_VERSION}.config"
        ;;
    pvm)
        # PVM has a separate immutable source pin and a tested 6.12 config.
        # Keep the default Amazon Linux bundle unchanged.
        source "${SCRIPT_DIR}/pvm-kernel-versions.env"
        kernel_repository="${GUEST_KERNEL_SOURCE_REPOSITORY:?missing PVM guest source repository}"
        base_config_path="resources/akernel/kernel/pvm-guest.config"
        ;;
    *) fail "AKERNEL_KERNEL_PROFILE must be kvm or pvm" ;;
esac

build_jobs="${AKERNEL_BUILD_JOBS:-$(nproc)}"
[[ "${build_jobs}" =~ ^[1-9][0-9]*$ ]] ||
    fail "AKERNEL_BUILD_JOBS must be a positive integer"

required_versions=(
    FIRECRACKER_VERSION
    GUEST_KERNEL_VERSION
    GUEST_KERNEL_TAG
    GUEST_KERNEL_SOURCE_BASE_URL
    GUEST_KERNEL_SOURCE_SHA256
)
for name in "${required_versions[@]}"; do
    [ -n "${!name:-}" ] || fail "${name} is empty in ${VERSIONS_FILE}"
done

[ "${release_tag%-akernel.*}" = "v${FIRECRACKER_VERSION}" ] ||
    fail "${release_tag} does not extend Firecracker v${FIRECRACKER_VERSION}"
[ "$(uname -m)" = "x86_64" ] ||
    fail "only x86_64 AKernel bundles are currently supported"
[ -z "$(git -C "${ROOT_DIR}" status --porcelain --untracked-files=no)" ] ||
    fail "tracked source changes must be committed before building a bundle"

for command_name in cargo curl file gcc gzip jq make realpath sha256sum tar; do
    command -v "${command_name}" >/dev/null 2>&1 ||
        fail "missing command: ${command_name}"
done

base_kernel_config="${ROOT_DIR}/${base_config_path}"
[ -f "${base_kernel_config}" ] ||
    fail "missing Firecracker guest kernel config: ${base_kernel_config}"
[ -f "${KERNEL_FRAGMENT}" ] ||
    fail "missing AKernel kernel fragment: ${KERNEL_FRAGMENT}"
sealed_block_helper="${ROOT_DIR}/tools/sealed-block/checkpoint.py"
[ -f "${sealed_block_helper}" ] ||
    fail "missing sealed-block checkpoint helper: ${sealed_block_helper}"

work_dir="$(mktemp -d)"
cleanup() {
    rm -rf -- "${work_dir}"
}
trap cleanup EXIT

mkdir -p "${output_dir}" "${work_dir}/linux" "${work_dir}/package"

# The bundle must carry the VMM this fork builds — the official upstream
# binary lacks the fork's snapshot API (snapshot_type, deferred_sync,
# mem_backend=Uffd). Build the static musl release from the checkout so
# the released bytes match the committed source.
log "building Firecracker VMM from ${ROOT_DIR} (musl release)"
(
    cd "${ROOT_DIR}"
    cargo build --locked --release --target x86_64-unknown-linux-musl -p firecracker
)
# The repository .cargo/config.toml redirects target-dir to
# build/cargo_target, an exported CARGO_TARGET_DIR overrides it, and a
# pristine checkout may have neither directory yet — resolve after the
# build by probing the candidates.
vmm_source_binary=""
for candidate in     "${CARGO_TARGET_DIR:-}"     "${ROOT_DIR}/build/cargo_target"     "${ROOT_DIR}/target"; do
    [ -n "${candidate}" ] || continue
    if [ -x "${candidate}/x86_64-unknown-linux-musl/release/firecracker" ]; then
        vmm_source_binary="${candidate}/x86_64-unknown-linux-musl/release/firecracker"
        break
    fi
done
[ -n "${vmm_source_binary}" ] ||
    fail "built Firecracker binary not found under CARGO_TARGET_DIR, build/cargo_target, or target"
"${vmm_source_binary}" --version | grep -F "Firecracker v${FIRECRACKER_VERSION}" ||
    fail "built VMM does not report Firecracker v${FIRECRACKER_VERSION}"

kernel_archive="${work_dir}/guest-kernel.tar.gz"
kernel_url="${GUEST_KERNEL_SOURCE_BASE_URL}/${GUEST_KERNEL_TAG}"
if [ -n "${AKERNEL_KERNEL_SOURCE_ARCHIVE:-}" ]; then
    log "using checksum-verified local guest kernel archive"
    cp -- "${AKERNEL_KERNEL_SOURCE_ARCHIVE}" "${kernel_archive}"
else
    log "downloading ${kernel_profile} guest kernel ${GUEST_KERNEL_TAG}"
    curl -fSL --retry 10 --retry-delay 2 --retry-all-errors \
        "${kernel_url}" -o "${kernel_archive}"
fi
printf '%s  %s\n' "${GUEST_KERNEL_SOURCE_SHA256}" \
    "${kernel_archive}" | sha256sum --check -
tar -xzf "${kernel_archive}" -C "${work_dir}/linux" --strip-components=1

log "building AKernel guest kernel"
cd "${work_dir}/linux"
cat "${base_kernel_config}" "${KERNEL_FRAGMENT}" >.config
make olddefconfig

required_kernel_config=(
    CONFIG_BLK_DEV_INITRD=y
    CONFIG_EROFS_FS=y
    CONFIG_EROFS_FS_XATTR=y
    CONFIG_EROFS_FS_POSIX_ACL=y
    CONFIG_EROFS_FS_SECURITY=y
    CONFIG_EROFS_FS_ZIP=y
    CONFIG_EXT4_FS=y
    CONFIG_FUSE_FS=y
    CONFIG_INET_DIAG=y
    CONFIG_INET_TCP_DIAG=y
    CONFIG_INET_DIAG_DESTROY=y
    CONFIG_OVERLAY_FS=y
    CONFIG_NF_TABLES_INET=y
    CONFIG_NF_TABLES_IPV6=y
    CONFIG_NFT_FIB_INET=y
    CONFIG_NFT_FIB_IPV4=y
    CONFIG_NFT_FIB_IPV6=y
    CONFIG_NFT_REDIR=y
    CONFIG_NFT_REJECT=y
    CONFIG_NFT_REJECT_INET=y
    CONFIG_NFT_REJECT_IPV4=y
    CONFIG_NFT_REJECT_IPV6=y
    CONFIG_USER_NS=y
    CONFIG_VIRTIO_BLK=y
    CONFIG_VIRTIO_FS=y
    CONFIG_VIRTIO_NET=y
    CONFIG_VIRTIO_VSOCKETS=y
)
if [ "${kernel_profile}" = pvm ]; then
    required_kernel_config+=(
        CONFIG_KVM_GUEST=y
        CONFIG_PVM_GUEST=y
        CONFIG_X86_PIE=y
        CONFIG_X86_INTEL_MEMORY_PROTECTION_KEYS=y
    )
fi
for config_value in "${required_kernel_config[@]}"; do
    grep -qx "${config_value}" .config ||
        fail "resolved kernel config is missing ${config_value}"
done
grep -qx '# CONFIG_EROFS_FS_ZIP_LZMA is not set' .config ||
    fail "resolved kernel config unexpectedly enables EROFS LZMA"
grep -qx '# CONFIG_FUSE_DAX is not set' .config ||
    fail "resolved kernel config unexpectedly enables FUSE DAX"

SOURCE_DATE_EPOCH=0 \
KBUILD_BUILD_TIMESTAMP='Thu Jan  1 00:00:00 UTC 1970' \
KBUILD_BUILD_USER=akernel \
KBUILD_BUILD_HOST=builder \
KBUILD_BUILD_VERSION=1 \
    make -j"${build_jobs}" vmlinux

kernel_release="$(make -s kernelrelease)"
source_commit="$(git -C "${ROOT_DIR}" rev-parse HEAD)"
source_repository="${GITHUB_REPOSITORY:-akernel-dev/firecracker}"
workflow_run_id="${GITHUB_RUN_ID:-local}"
bundle_dir_name="release-${release_tag}-x86_64"
bundle_dir="${work_dir}/package/${bundle_dir_name}"
mkdir -p "${bundle_dir}/licenses/firecracker" \
    "${bundle_dir}/licenses/linux" \
    "${bundle_dir}/tools/sealed-block"

install -m 0755 "${vmm_source_binary}" "${bundle_dir}/firecracker"
install -m 0755 "${sealed_block_helper}" "${bundle_dir}/tools/sealed-block/checkpoint.py"
install -m 0644 vmlinux "${bundle_dir}/vmlinux"
install -m 0644 .config "${bundle_dir}/kernel.config"
install -m 0644 COPYING "${bundle_dir}/licenses/linux/COPYING"
for license_file in LICENSE NOTICE THIRD-PARTY; do
    install -m 0644 "${ROOT_DIR}/${license_file}" \
        "${bundle_dir}/licenses/firecracker/${license_file}"
done

vmm_sha256="$(sha256sum "${bundle_dir}/firecracker" | cut -d ' ' -f 1)"
sealed_helper_sha256="$(sha256sum "${bundle_dir}/tools/sealed-block/checkpoint.py" | cut -d ' ' -f 1)"
kernel_sha256="$(sha256sum "${bundle_dir}/vmlinux" | cut -d ' ' -f 1)"
kernel_config_sha256="$(sha256sum "${bundle_dir}/kernel.config" | cut -d ' ' -f 1)"
base_config_sha256="$(sha256sum "${base_kernel_config}" | cut -d ' ' -f 1)"
fragment_sha256="$(sha256sum "${KERNEL_FRAGMENT}" | cut -d ' ' -f 1)"
compiler_version="$(gcc --version | head -n 1)"

jq -n \
    --arg repository "${source_repository}" \
    --arg commit "${source_commit}" \
    --arg workflow_run_id "${workflow_run_id}" \
    --arg release_tag "${release_tag}" \
    --arg architecture x86_64 \
    --arg kernel_profile "${kernel_profile}" \
    --arg vmm_version "v${FIRECRACKER_VERSION}" \
    --arg vmm_url "https://github.com/${source_repository}/tree/${source_commit}" \
    --arg vmm_sha256 "${vmm_sha256}" \
    --arg sealed_helper_path "tools/sealed-block/checkpoint.py" \
    --arg sealed_helper_sha256 "${sealed_helper_sha256}" \
    --arg kernel_repository "${kernel_repository}" \
    --arg kernel_tag "${GUEST_KERNEL_TAG}" \
    --arg kernel_url "${kernel_url}" \
    --arg kernel_source_sha256 "${GUEST_KERNEL_SOURCE_SHA256}" \
    --arg kernel_release "${kernel_release}" \
    --arg kernel_sha256 "${kernel_sha256}" \
    --arg kernel_config_sha256 "${kernel_config_sha256}" \
    --arg base_config "${base_config_path}" \
    --arg base_config_sha256 "${base_config_sha256}" \
    --arg fragment resources/akernel/kernel/akernel.config \
    --arg fragment_sha256 "${fragment_sha256}" \
    --arg compiler "${compiler_version}" \
    '{
        schema: 1,
        component: "akernel-firecracker-runtime",
        repository: $repository,
        commit: $commit,
        workflow_run_id: $workflow_run_id,
        release_tag: $release_tag,
        architecture: $architecture,
        kernel_profile: $kernel_profile,
        vmm: {
            source: "fork-source-build",
            version: $vmm_version,
            url: $vmm_url,
            binary_sha256: $vmm_sha256
        },
        sealed_block_helper: {
            path: $sealed_helper_path,
            sha256: $sealed_helper_sha256
        },
        guest_kernel: {
            repository: $kernel_repository,
            source_tag: $kernel_tag,
            source_url: $kernel_url,
            source_sha256: $kernel_source_sha256,
            release: $kernel_release,
            image_sha256: $kernel_sha256,
            config_sha256: $kernel_config_sha256,
            base_config: $base_config,
            base_config_sha256: $base_config_sha256,
            fragment: $fragment,
            fragment_sha256: $fragment_sha256,
            compiler: $compiler
        }
    }' >"${bundle_dir}/manifest.json"

(
    cd "${bundle_dir}"
    find . -type f ! -name SHA256SUMS -print0 |
        LC_ALL=C sort -z |
        xargs -0 sha256sum >SHA256SUMS
)

archive_name="firecracker-${release_tag}-x86_64.tgz"
manifest_name="firecracker-${release_tag}-x86_64.manifest.json"
tar --sort=name --mtime='@0' --owner=0 --group=0 --numeric-owner \
    --format=gnu -C "${work_dir}/package" -cf - "${bundle_dir_name}" |
    gzip -n -9 >"${output_dir}/${archive_name}"
cp "${bundle_dir}/manifest.json" "${output_dir}/${manifest_name}"
(
    cd "${output_dir}"
    sha256sum "${archive_name}" >"${archive_name}.sha256"
)

log "created ${output_dir}/${archive_name}"
