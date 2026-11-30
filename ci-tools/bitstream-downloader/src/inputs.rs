// Licensed under the Apache-2.0 license

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;

use crate::Manifest;
use crate::builder::{Board, MatrixEntry, Release, VariantSpec, all_specs};

pub const DEFAULT_GCS_BUCKET: &str = "caliptra-github-ci-bitstreams";
pub const DEFAULT_GCS_BASE_URL: &str = "https://storage.googleapis.com";
pub const DEFAULT_GITHUB_REPOSITORY: &str = "chipsalliance/caliptra-infra";

const VIVADO_FPGA_SRC_EXTS: &[&str] = &[
    "sv", "svh", "v", "vh", "vhdl", "vhd", "xdc", "patch", "vmem", "hex", "coe", "mem", "tcl",
];
const HDL_EXTS: &[&str] = &[
    "sv", "svh", "v", "vh", "vhdl", "vhd", "h", "vmem", "hex", "coe", "mem",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SubmoduleHashRole {
    CaliptraRtl1x,
    CaliptraRtl2x,
    CaliptraSsCore,
    CaliptraSs20Or21Subsystem,
    CaliptraSs22Subsystem,
    AdamsBridge,
    I3cCore,
    Usb2,
}

#[derive(Clone, Debug)]
pub struct ExistingConfig {
    pub bucket: String,
    pub api_base_url: String,
    pub download_base_url: String,
    pub repository: String,
}

impl Default for ExistingConfig {
    fn default() -> Self {
        Self {
            bucket: DEFAULT_GCS_BUCKET.to_string(),
            api_base_url: DEFAULT_GCS_BASE_URL.to_string(),
            download_base_url: DEFAULT_GCS_BASE_URL.to_string(),
            repository: DEFAULT_GITHUB_REPOSITORY.to_string(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct GcsObjectListResponse {
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
    #[serde(default)]
    items: Vec<GcsObjectItem>,
}

#[derive(Debug, Deserialize)]
struct GcsObjectItem {
    name: String,
    #[serde(rename = "timeCreated", default)]
    time_created: String,
}

#[derive(Clone, Debug)]
struct PublishedManifestRef {
    commit: String,
    time_created: String,
}

fn has_ext(path: &str, allowed: &[&str]) -> bool {
    let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    allowed.iter().any(|cand| ext.eq_ignore_ascii_case(cand))
}

fn has_rtl_segment(path: &str) -> bool {
    if !path.starts_with("src/") {
        return false;
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() < 3 {
        return false;
    }
    let dirs = &segments[1..segments.len() - 1];
    dirs.contains(&"rtl")
        && !dirs.iter().any(|&seg| {
            matches!(
                seg,
                "tb" | "testbench"
                    | "test_suites"
                    | "asserts"
                    | "coverage"
                    | "formal"
                    | "uvmf_caliptra_top"
            )
        })
}

/// Returns true if `path` under `fpga_dir` is a Vivado build input rather than docs/SW/tests.
pub fn is_vivado_fpga_file(fpga_dir: &str, path: &str, segmented: bool) -> bool {
    let Some(rel) = path
        .strip_prefix(fpga_dir)
        .and_then(|rest| rest.strip_prefix('/'))
    else {
        return false;
    };
    if !rel.contains('/') {
        return rel.ends_with(".tcl") || (segmented && rel.ends_with(".ncr"));
    }
    if let Some(src_rel) = rel.strip_prefix("src/") {
        return !src_rel.is_empty() && has_ext(src_rel, VIVADO_FPGA_SRC_EXTS);
    }
    false
}

/// Returns true if `path` inside `caliptra-rtl` is compiled or included by Vivado.
pub fn is_vivado_caliptra_rtl_blob(path: &str, exclude_kv_reg: bool) -> bool {
    if path.starts_with("src/spi_host/rtl/") || path == "src/ecc/rtl/ecc_ram_tdp_file.sv" {
        return false;
    }
    if exclude_kv_reg && path == "src/keyvault/rtl/kv_reg.sv" {
        return false;
    }
    has_rtl_segment(path) && has_ext(path, HDL_EXTS)
}

/// Returns true if `path` inside `adams-bridge` is compiled or included by Vivado.
pub fn is_vivado_adams_bridge_blob(path: &str) -> bool {
    has_rtl_segment(path) && has_ext(path, HDL_EXTS)
}

/// Returns true if `path` inside `caliptra-ss` is directly compiled or included by subsystem Vivado builds.
pub fn is_vivado_caliptra_ss_blob(path: &str) -> bool {
    path == "src/riscv_core/veer_el2/tb/icache_macros.svh"
        || path == "src/fuse_ctrl/data/otp-img.2048.vmem"
        || path == "src/integration/testbench/prim_generic_otp.sv"
        || (has_rtl_segment(path) && has_ext(path, HDL_EXTS))
}

/// Returns true if `path` inside `i3c-core` or `usb2` is compiled or included by Vivado.
pub fn is_vivado_i3c_or_usb2_blob(path: &str) -> bool {
    path.starts_with("src/") && has_ext(path, HDL_EXTS)
}

fn dir_has_entries(dir: &Path) -> Result<bool> {
    if !dir.is_dir() {
        return Ok(false);
    }
    let mut rd =
        fs::read_dir(dir).with_context(|| format!("failed reading directory {}", dir.display()))?;
    Ok(rd.next().transpose()?.is_some())
}

fn hash_file_sha256(path: &Path) -> Result<(u64, [u8; 32])> {
    let mut file = File::open(path)
        .with_context(|| format!("failed opening {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("failed reading {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hasher.finalize().into()))
}

fn hash_file_list(mut entries: Vec<(String, PathBuf)>) -> Result<String> {
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    for (rel_path, full_path) in entries {
        let (len, digest) = hash_file_sha256(&full_path)?;
        hasher.update(rel_path.as_bytes());
        hasher.update(b"\0");
        hasher.update(len.to_le_bytes());
        hasher.update(b"\0");
        hasher.update(digest);
        hasher.update(b"\n");
    }
    Ok(hex::encode(hasher.finalize()))
}

fn collect_filtered_files<F>(
    dir: &Path,
    rel_prefix: &str,
    predicate: &F,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()>
where
    F: Fn(&str) -> bool,
{
    if !dir.is_dir() {
        return Ok(());
    }
    let entries =
        fs::read_dir(dir).with_context(|| format!("failed reading directory {}", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" {
            continue;
        }
        let path = entry.path();
        let rel_path = if rel_prefix.is_empty() {
            name_str.into_owned()
        } else {
            format!("{rel_prefix}/{name_str}")
        };
        let ft = entry.file_type()?;
        if !ft.is_symlink() && ft.is_dir() {
            collect_filtered_files(&path, &rel_path, predicate, out)?;
        } else if path.is_file() && predicate(&rel_path) {
            out.push((rel_path, path));
        }
    }
    Ok(())
}

fn require_or_check_dir(dir: &Path, require_populated: bool, label: &str) -> Result<bool> {
    if dir_has_entries(dir)? {
        return Ok(true);
    }
    if require_populated {
        bail!(
            "{label} directory {} is missing or empty; ensure submodules are initialized recursively",
            dir.display()
        );
    }
    Ok(false)
}

fn optional_submod_dir_ready(dir: &Path, require_populated: bool, label: &str) -> Result<bool> {
    if !dir.exists() {
        return Ok(false);
    }
    require_or_check_dir(dir, require_populated, label)
}

/// Computes and caches direct filesystem SHA-256 hashes of Vivado inputs.
#[derive(Default)]
pub struct DirInputHasher {
    fpga_cache: HashMap<(PathBuf, String, bool), Option<String>>,
    submod_cache: HashMap<(PathBuf, String, SubmoduleHashRole, bool), Option<String>>,
}

impl DirInputHasher {
    pub fn new() -> Self {
        Self::default()
    }

    fn submodule_role(spec: &VariantSpec) -> SubmoduleHashRole {
        if spec.release == Release::V1x {
            return SubmoduleHashRole::CaliptraRtl1x;
        }
        if !spec.fpga_dir.contains("/subsystem/") {
            return SubmoduleHashRole::CaliptraSsCore;
        }
        if spec.release == Release::V2_2 {
            SubmoduleHashRole::CaliptraSs22Subsystem
        } else {
            SubmoduleHashRole::CaliptraSs20Or21Subsystem
        }
    }

    fn hash_fpga_dir(
        &mut self,
        root: &Path,
        fpga_dir: &str,
        segmented: bool,
    ) -> Result<Option<String>> {
        let key = (root.to_path_buf(), fpga_dir.to_string(), segmented);
        if let Some(cached) = self.fpga_cache.get(&key) {
            return Ok(cached.clone());
        }

        let abs_dir = root.join(fpga_dir);
        if !abs_dir.is_dir() {
            self.fpga_cache.insert(key, None);
            return Ok(None);
        }

        let mut collected = Vec::new();
        let top_entries = fs::read_dir(&abs_dir)
            .with_context(|| format!("failed reading fpga directory {}", abs_dir.display()))?;
        for entry in top_entries {
            let entry = entry?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == ".git" {
                continue;
            }
            let path = entry.path();
            let ft = entry.file_type()?;
            if name_str == "src" && !ft.is_symlink() && ft.is_dir() {
                collect_filtered_files(
                    &path,
                    "src",
                    &|rel| {
                        let repo_rel = format!("{fpga_dir}/{rel}");
                        is_vivado_fpga_file(fpga_dir, &repo_rel, segmented)
                    },
                    &mut collected,
                )?;
            } else if path.is_file() {
                let repo_rel = format!("{fpga_dir}/{name_str}");
                if is_vivado_fpga_file(fpga_dir, &repo_rel, segmented) {
                    collected.push((name_str.into_owned(), path));
                }
            }
        }

        let digest = Some(hash_file_list(collected)?);
        self.fpga_cache.insert(key, digest.clone());
        Ok(digest)
    }

    fn hash_submod_src_tree<F>(dir: &Path, predicate: F) -> Result<String>
    where
        F: Fn(&str) -> bool,
    {
        let mut collected = Vec::new();
        let src_dir = dir.join("src");
        if src_dir.is_dir() {
            collect_filtered_files(&src_dir, "src", &predicate, &mut collected)?;
        }
        hash_file_list(collected)
    }

    fn hash_submodule_dir(
        &mut self,
        root: &Path,
        submod_rel: &str,
        role: SubmoduleHashRole,
        require_populated: bool,
    ) -> Result<Option<String>> {
        let key = (
            root.to_path_buf(),
            submod_rel.to_string(),
            role,
            require_populated,
        );
        if let Some(cached) = self.submod_cache.get(&key) {
            return Ok(cached.clone());
        }

        let abs_dir = root.join(submod_rel);
        if !require_or_check_dir(&abs_dir, require_populated, "submodule")? {
            self.submod_cache.insert(key, None);
            return Ok(None);
        }

        let mut hasher = Sha256::new();
        match role {
            SubmoduleHashRole::CaliptraRtl1x => {
                let rtl_hash =
                    Self::hash_submod_src_tree(&abs_dir, |p| is_vivado_caliptra_rtl_blob(p, true))?;
                hasher.update(b"rtl1x:");
                hasher.update(rtl_hash.as_bytes());
            }
            SubmoduleHashRole::CaliptraRtl2x => {
                let rtl_hash = Self::hash_submod_src_tree(&abs_dir, |p| {
                    is_vivado_caliptra_rtl_blob(p, false)
                })?;
                hasher.update(b"rtl2x:");
                hasher.update(rtl_hash.as_bytes());

                let adb_rel = format!("{submod_rel}/submodules/adams-bridge");
                let adb_dir = root.join(&adb_rel);
                if adb_dir.exists() {
                    let Some(adb_hash) = self.hash_submodule_dir(
                        root,
                        &adb_rel,
                        SubmoduleHashRole::AdamsBridge,
                        require_populated,
                    )?
                    else {
                        self.submod_cache.insert(key, None);
                        return Ok(None);
                    };
                    hasher.update(b"\0adams-bridge:");
                    hasher.update(adb_hash.as_bytes());
                }
            }
            SubmoduleHashRole::AdamsBridge => {
                let adb_hash = Self::hash_submod_src_tree(&abs_dir, is_vivado_adams_bridge_blob)?;
                hasher.update(b"adb:");
                hasher.update(adb_hash.as_bytes());
            }
            SubmoduleHashRole::I3cCore | SubmoduleHashRole::Usb2 => {
                let ip_hash = Self::hash_submod_src_tree(&abs_dir, is_vivado_i3c_or_usb2_blob)?;
                hasher.update(b"ip:");
                hasher.update(ip_hash.as_bytes());
            }
            SubmoduleHashRole::CaliptraSsCore => {
                let rtl_rel = format!("{submod_rel}/third_party/caliptra-rtl");
                let Some(rtl_hash) = self.hash_submodule_dir(
                    root,
                    &rtl_rel,
                    SubmoduleHashRole::CaliptraRtl2x,
                    require_populated,
                )?
                else {
                    self.submod_cache.insert(key, None);
                    return Ok(None);
                };
                hasher.update(b"ss-core:");
                hasher.update(rtl_hash.as_bytes());
            }
            SubmoduleHashRole::CaliptraSs20Or21Subsystem
            | SubmoduleHashRole::CaliptraSs22Subsystem => {
                let ss_hash = Self::hash_submod_src_tree(&abs_dir, is_vivado_caliptra_ss_blob)?;
                hasher.update(b"ss-sub:");
                hasher.update(ss_hash.as_bytes());

                let rtl_rel = format!("{submod_rel}/third_party/caliptra-rtl");
                let Some(rtl_hash) = self.hash_submodule_dir(
                    root,
                    &rtl_rel,
                    SubmoduleHashRole::CaliptraRtl2x,
                    require_populated,
                )?
                else {
                    self.submod_cache.insert(key, None);
                    return Ok(None);
                };
                hasher.update(b"\0rtl:");
                hasher.update(rtl_hash.as_bytes());

                let i3c_rel = format!("{submod_rel}/third_party/i3c-core");
                let i3c_dir = root.join(&i3c_rel);
                if optional_submod_dir_ready(&i3c_dir, require_populated, "nested i3c-core")? {
                    if let Some(i3c_hash) = self.hash_submodule_dir(
                        root,
                        &i3c_rel,
                        SubmoduleHashRole::I3cCore,
                        require_populated,
                    )? {
                        hasher.update(b"\0i3c:");
                        hasher.update(i3c_hash.as_bytes());
                    }
                } else if i3c_dir.exists() {
                    self.submod_cache.insert(key, None);
                    return Ok(None);
                }

                if role == SubmoduleHashRole::CaliptraSs22Subsystem {
                    let usb_rel = format!("{submod_rel}/third_party/usb2");
                    let usb_dir = root.join(&usb_rel);
                    if optional_submod_dir_ready(&usb_dir, require_populated, "nested usb2")? {
                        if let Some(usb_hash) = self.hash_submodule_dir(
                            root,
                            &usb_rel,
                            SubmoduleHashRole::Usb2,
                            require_populated,
                        )? {
                            hasher.update(b"\0usb2:");
                            hasher.update(usb_hash.as_bytes());
                        }
                    } else if usb_dir.exists() {
                        self.submod_cache.insert(key, None);
                        return Ok(None);
                    }
                }
            }
        }

        let digest = Some(hex::encode(hasher.finalize()));
        self.submod_cache.insert(key, digest.clone());
        Ok(digest)
    }

    /// Computes a deterministic SHA-256 fingerprint of all Vivado input files under `root`.
    ///
    /// When `require_populated` is true, missing or empty submodule directories fail with an
    /// error; when false, missing/unpopulated directories return `Ok(None)`.
    pub fn variant_input_hash(
        &mut self,
        root: &Path,
        spec: &VariantSpec,
        require_populated: bool,
    ) -> Result<Option<String>> {
        let Some(fpga_hash) = self.hash_fpga_dir(root, spec.fpga_dir, spec.segmented)? else {
            return Ok(None);
        };
        let role = Self::submodule_role(spec);
        let Some(submod_hash) =
            self.hash_submodule_dir(root, spec.submodule_path, role, require_populated)?
        else {
            return Ok(None);
        };

        let mut hasher = Sha256::new();
        hasher.update(b"caliptra-bitstream-input-v1\n");
        hasher.update(spec.variant.as_str().as_bytes());
        hasher.update(b"\n");
        hasher.update(if spec.segmented { b"1" } else { b"0" });
        hasher.update(b"\n");
        for arg in spec.tclargs {
            hasher.update(arg.as_bytes());
            hasher.update(b"\0");
        }
        hasher.update(b"\nfpga:");
        hasher.update(fpga_hash.as_bytes());
        hasher.update(b"\nsubmod:");
        hasher.update(submod_hash.as_bytes());
        Ok(Some(hex::encode(hasher.finalize())))
    }
}

/// Computes `variant_input_hash` directly from `root` if `spec`'s directories are populated.
pub fn compute_variant_input_hash(root: &Path, spec: &VariantSpec) -> Result<Option<String>> {
    let mut hasher = DirInputHasher::new();
    hasher.variant_input_hash(root, spec, false)
}

fn manifest_has_required_artifacts(manifest: &Manifest, spec: &VariantSpec) -> bool {
    if manifest.caliptra_variant != spec.variant.as_str() || manifest.segmented != spec.segmented {
        return false;
    }
    match spec.board {
        Board::Zcu104 => {
            manifest.bin_url.as_deref().is_some_and(|s| !s.is_empty())
                && manifest.bin_hash.as_deref().is_some_and(|s| !s.is_empty())
        }
        Board::Vck190 => {
            let has_xsa = manifest.xsa_url.as_deref().is_some_and(|s| !s.is_empty())
                && manifest.xsa_hash.as_deref().is_some_and(|s| !s.is_empty());
            let has_pdi = !spec.segmented
                || (manifest.pdi_url.as_deref().is_some_and(|s| !s.is_empty())
                    && manifest.pdi_hash.as_deref().is_some_and(|s| !s.is_empty()));
            has_xsa && has_pdi
        }
    }
}

struct GcsClient {
    http: reqwest::Client,
    config: ExistingConfig,
}

impl GcsClient {
    fn new(config: ExistingConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(30))
            .build()
            .context("failed to construct reqwest client for existing manifest lookup")?;
        Ok(Self { http, config })
    }

    async fn list_published_manifests(
        &self,
    ) -> Result<BTreeMap<String, Vec<PublishedManifestRef>>> {
        let mut by_variant: BTreeMap<String, Vec<PublishedManifestRef>> = BTreeMap::new();
        let mut page_token: Option<String> = None;
        let url = format!(
            "{}/storage/v1/b/{}/o",
            self.config.api_base_url.trim_end_matches('/'),
            self.config.bucket
        );

        loop {
            let mut params = vec![
                ("prefix", "v1/".to_string()),
                ("matchGlob", "v1/*/*/manifest.toml".to_string()),
                (
                    "fields",
                    "nextPageToken,items(name,timeCreated)".to_string(),
                ),
            ];
            if let Some(token) = &page_token {
                params.push(("pageToken", token.clone()));
            }
            let resp = self
                .http
                .get(&url)
                .query(&params)
                .send()
                .await
                .context("failed querying GCS manifest index")?;
            if !resp.status().is_success() {
                bail!("GCS manifest list returned HTTP {}", resp.status());
            }
            let body: GcsObjectListResponse = resp
                .json()
                .await
                .context("failed parsing GCS object list response")?;

            for item in body.items {
                let parts: Vec<&str> = item.name.split('/').collect();
                if parts.len() == 4 && parts[0] == "v1" && parts[3] == "manifest.toml" {
                    by_variant.entry(parts[2].to_string()).or_default().push(
                        PublishedManifestRef {
                            commit: parts[1].to_string(),
                            time_created: item.time_created,
                        },
                    );
                }
            }

            if let Some(next) = body.next_page_token.filter(|s| !s.is_empty()) {
                page_token = Some(next);
            } else {
                break;
            }
        }

        for entries in by_variant.values_mut() {
            entries.sort_by(|a, b| {
                b.time_created
                    .cmp(&a.time_created)
                    .then_with(|| b.commit.cmp(&a.commit))
            });
        }

        Ok(by_variant)
    }

    async fn check_manifest(
        http: reqwest::Client,
        config: ExistingConfig,
        commit_sha: String,
        spec: &'static VariantSpec,
        target_input_hash: String,
    ) -> Result<Option<String>> {
        let url = format!(
            "{}/{}/v1/{}/{}/manifest.toml",
            config.download_base_url.trim_end_matches('/'),
            config.bucket,
            commit_sha,
            spec.variant.as_str()
        );
        let resp = http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("failed fetching {url}"))?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let body = resp.text().await.context("failed reading manifest body")?;
        let manifest = match Manifest::from_toml(&body) {
            Ok(m) => m,
            Err(_) => return Ok(None),
        };
        if !config.repository.is_empty() && manifest.repository != config.repository {
            return Ok(None);
        }
        if !manifest_has_required_artifacts(&manifest, spec) {
            return Ok(None);
        }
        if manifest.input_hash.as_deref() != Some(target_input_hash.as_str()) {
            return Ok(None);
        }
        Ok(Some(url))
    }

    async fn find_matching_manifest(
        &self,
        refs: &[PublishedManifestRef],
        spec: &'static VariantSpec,
        target_input_hash: &str,
    ) -> Option<String> {
        const CONCURRENCY: usize = 8;
        for chunk in refs.chunks(CONCURRENCY) {
            let mut set = JoinSet::new();
            for (idx, item) in chunk.iter().enumerate() {
                let http = self.http.clone();
                let config = self.config.clone();
                let commit = item.commit.clone();
                let hash = target_input_hash.to_string();
                set.spawn(async move {
                    let res = Self::check_manifest(http, config, commit.clone(), spec, hash).await;
                    (idx, commit, res)
                });
            }
            let mut ordered: Vec<(usize, String, Result<Option<String>>)> =
                Vec::with_capacity(chunk.len());
            while let Some(joined) = set.join_next().await {
                if let Ok(item) = joined {
                    ordered.push(item);
                }
            }
            ordered.sort_by_key(|(idx, _, _)| *idx);
            for (_, commit, res) in ordered {
                match res {
                    Ok(Some(url)) => return Some(url),
                    Ok(None) => {}
                    Err(err) => {
                        eprintln!(
                            "ci-matrix: warning: failed verifying GCS manifest for {} at {commit}: {err:#}",
                            spec.variant
                        );
                    }
                }
            }
        }
        None
    }
}

/// Computes the GitHub Actions matrix entries for a `push` event using direct filesystem hashing.
///
/// Only published variants (`*-segmented` and 1.x ZCU104) are eligible. When `before_root` is
/// provided and contains populated Vivado files for a variant, variants whose Vivado file-set
/// SHA-256 fingerprint did not change between `before_root` and `after_root` are excluded. If
/// `existing_config` is provided, remaining variants whose `input_hash` matches an existing
/// published GCS manifest for this repository are skipped.
pub async fn compute_push_matrix(
    after_root: &Path,
    before_root: Option<&Path>,
    existing_config: Option<&ExistingConfig>,
) -> Result<Vec<MatrixEntry>> {
    let eligible: Vec<&'static VariantSpec> = all_specs().filter(|s| s.publish).collect();
    let mut hasher = DirInputHasher::new();

    struct Candidate {
        spec: &'static VariantSpec,
        input_hash: String,
    }

    let mut candidates = Vec::new();
    for spec in eligible {
        let Some(after_hash) = hasher.variant_input_hash(after_root, spec, true)? else {
            eprintln!(
                "ci-matrix: skip {} (target paths missing under {})",
                spec.variant,
                after_root.display()
            );
            continue;
        };

        if let Some(before) = before_root {
            if let Some(before_hash) = hasher.variant_input_hash(before, spec, false)? {
                if before_hash == after_hash {
                    eprintln!(
                        "ci-matrix: skip {} (Vivado inputs unchanged; fingerprint {after_hash})",
                        spec.variant
                    );
                    continue;
                }
            }
        }

        candidates.push(Candidate {
            spec,
            input_hash: after_hash,
        });
    }

    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let Some(existing_cfg) = existing_config else {
        for cand in &candidates {
            eprintln!(
                "ci-matrix: build {} (inputs {})",
                cand.spec.variant, cand.input_hash
            );
        }
        return Ok(candidates
            .into_iter()
            .map(|c| c.spec.to_matrix_entry())
            .collect());
    };

    let gcs_client = match GcsClient::new(existing_cfg.clone()) {
        Ok(client) => client,
        Err(err) => {
            eprintln!("ci-matrix: warning: existing manifest lookup unavailable ({err:#})");
            return Ok(candidates
                .into_iter()
                .map(|c| c.spec.to_matrix_entry())
                .collect());
        }
    };

    let published_by_variant = match gcs_client.list_published_manifests().await {
        Ok(map) => map,
        Err(err) => {
            eprintln!("ci-matrix: warning: failed listing GCS manifests ({err:#})");
            return Ok(candidates
                .into_iter()
                .map(|c| c.spec.to_matrix_entry())
                .collect());
        }
    };

    let mut selected = Vec::new();
    for cand in candidates {
        let existing_url = if let Some(refs) = published_by_variant.get(cand.spec.variant.as_str())
        {
            gcs_client
                .find_matching_manifest(refs, cand.spec, &cand.input_hash)
                .await
        } else {
            None
        };

        if let Some(url) = existing_url {
            eprintln!(
                "ci-matrix: skip {} (matching inputs {} already published at {url})",
                cand.spec.variant, cand.input_hash
            );
        } else {
            eprintln!(
                "ci-matrix: build {} (inputs {})",
                cand.spec.variant, cand.input_hash
            );
            selected.push(cand.spec.to_matrix_entry());
        }
    }

    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::Variant;
    use std::collections::BTreeSet;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn write_file_tree(root: &Path, files: &[(&str, &str)]) {
        for (rel, content) in files {
            let full = root.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content.as_bytes()).unwrap();
        }
    }

    fn copy_dir_recursive(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let src_path = entry.path();
            let dst_path = dst.join(entry.file_name());
            if src_path.is_dir() {
                copy_dir_recursive(&src_path, &dst_path);
            } else {
                fs::copy(&src_path, &dst_path).unwrap();
            }
        }
    }

    fn seed_all_releases_fs(root: &Path) {
        write_file_tree(
            root,
            &[
                // 1.x FPGA + both 1.x RTL submodules
                ("hw/1.x/fpga/fpga_configuration.tcl", "# 1x tcl\n"),
                (
                    "hw/1.x/fpga/src/caliptra_fpga_top.sv",
                    "module top1x; endmodule\n",
                ),
                ("hw/1.x/fpga/README.md", "docs\n"),
                (
                    "hw/1.x/1.0/rtl/src/soc_ifc/rtl/soc.sv",
                    "module soc10; endmodule\n",
                ),
                (
                    "hw/1.x/1.0/rtl/src/keyvault/rtl/kv_reg.sv",
                    "module kv_reg; endmodule\n",
                ),
                (
                    "hw/1.x/latest/rtl/src/soc_ifc/rtl/soc.sv",
                    "module soclatest; endmodule\n",
                ),
                // 2.0, 2.1, 2.2 FPGA + caliptra-ss submodules
                ("hw/2.0/core/fpga/fpga_configuration.tcl", "# 2.0 core\n"),
                ("hw/2.0/core/fpga/saved_noc_solution.ncr", "noc\n"),
                (
                    "hw/2.0/core/fpga/src/caliptra_fpga_top.sv",
                    "module top20c; endmodule\n",
                ),
                (
                    "hw/2.0/subsystem/fpga/fpga_configuration.tcl",
                    "# 2.0 sub\n",
                ),
                ("hw/2.0/subsystem/fpga/saved_noc_solution.ncr", "noc\n"),
                (
                    "hw/2.0/subsystem/fpga/src/caliptra_fpga_top.sv",
                    "module top20s; endmodule\n",
                ),
                (
                    "hw/2.0/caliptra-ss/src/integration/rtl/ss.sv",
                    "module ss20; endmodule\n",
                ),
                (
                    "hw/2.0/caliptra-ss/third_party/caliptra-rtl/src/soc_ifc/rtl/soc.sv",
                    "module rtl20; endmodule\n",
                ),
                (
                    "hw/2.0/caliptra-ss/third_party/caliptra-rtl/submodules/adams-bridge/src/abr_top/rtl/abr.sv",
                    "module abr20; endmodule\n",
                ),
                (
                    "hw/2.0/caliptra-ss/third_party/i3c-core/src/i3c.sv",
                    "module i3c20; endmodule\n",
                ),
                ("hw/2.1/core/fpga/fpga_configuration.tcl", "# 2.1 core\n"),
                ("hw/2.1/core/fpga/saved_noc_solution.ncr", "noc\n"),
                (
                    "hw/2.1/core/fpga/src/caliptra_fpga_top.sv",
                    "module top21c; endmodule\n",
                ),
                (
                    "hw/2.1/subsystem/fpga/fpga_configuration.tcl",
                    "# 2.1 sub\n",
                ),
                ("hw/2.1/subsystem/fpga/saved_noc_solution.ncr", "noc\n"),
                (
                    "hw/2.1/subsystem/fpga/src/caliptra_fpga_top.sv",
                    "module top21s; endmodule\n",
                ),
                (
                    "hw/2.1/caliptra-ss/src/integration/rtl/ss.sv",
                    "module ss21; endmodule\n",
                ),
                (
                    "hw/2.1/caliptra-ss/third_party/caliptra-rtl/src/soc_ifc/rtl/soc.sv",
                    "module rtl21; endmodule\n",
                ),
                (
                    "hw/2.1/caliptra-ss/third_party/caliptra-rtl/submodules/adams-bridge/src/abr_top/rtl/abr.sv",
                    "module abr21; endmodule\n",
                ),
                (
                    "hw/2.1/caliptra-ss/third_party/i3c-core/src/i3c.sv",
                    "module i3c21; endmodule\n",
                ),
                ("hw/2.2/core/fpga/fpga_configuration.tcl", "# 2.2 core\n"),
                ("hw/2.2/core/fpga/saved_noc_solution.ncr", "noc\n"),
                (
                    "hw/2.2/core/fpga/src/caliptra_fpga_top.sv",
                    "module top22c; endmodule\n",
                ),
                (
                    "hw/2.2/subsystem/fpga/fpga_configuration.tcl",
                    "# 2.2 sub\n",
                ),
                ("hw/2.2/subsystem/fpga/saved_noc_solution.ncr", "noc\n"),
                (
                    "hw/2.2/subsystem/fpga/src/caliptra_fpga_top.sv",
                    "module top22s; endmodule\n",
                ),
                (
                    "hw/2.2/caliptra-ss/src/integration/rtl/ss.sv",
                    "module ss22; endmodule\n",
                ),
                (
                    "hw/2.2/caliptra-ss/src/fuse_ctrl/rtl/otp.sv",
                    "module otp22; endmodule\n",
                ),
                (
                    "hw/2.2/caliptra-ss/third_party/caliptra-rtl/src/soc_ifc/rtl/soc.sv",
                    "module rtl22; endmodule\n",
                ),
                (
                    "hw/2.2/caliptra-ss/third_party/caliptra-rtl/src/spi_host/rtl/spi.sv",
                    "module spi22; endmodule\n",
                ),
                (
                    "hw/2.2/caliptra-ss/third_party/caliptra-rtl/submodules/adams-bridge/src/abr_top/rtl/abr.sv",
                    "module abr22; endmodule\n",
                ),
                (
                    "hw/2.2/caliptra-ss/third_party/i3c-core/src/i3c.sv",
                    "module i3c22; endmodule\n",
                ),
                (
                    "hw/2.2/caliptra-ss/third_party/usb2/src/usb2.sv",
                    "module usb22; endmodule\n",
                ),
            ],
        );
    }

    #[test]
    fn vivado_path_predicates() {
        assert!(is_vivado_fpga_file(
            "hw/2.2/subsystem/fpga",
            "hw/2.2/subsystem/fpga/fpga_configuration.tcl",
            true
        ));
        assert!(is_vivado_fpga_file(
            "hw/2.2/subsystem/fpga",
            "hw/2.2/subsystem/fpga/saved_noc_solution.ncr",
            true
        ));
        assert!(!is_vivado_fpga_file(
            "hw/2.2/subsystem/fpga",
            "hw/2.2/subsystem/fpga/saved_noc_solution.ncr",
            false
        ));
        assert!(is_vivado_fpga_file(
            "hw/2.2/subsystem/fpga",
            "hw/2.2/subsystem/fpga/src/caliptra_fpga_top.sv",
            true
        ));
        assert!(!is_vivado_fpga_file(
            "hw/2.2/subsystem/fpga",
            "hw/2.2/subsystem/fpga/README.md",
            true
        ));
        assert!(!is_vivado_fpga_file(
            "hw/2.2/subsystem/fpga",
            "hw/2.2/subsystem/fpga/tests/test_smoke.py",
            true
        ));
        assert!(!is_vivado_fpga_file(
            "hw/2.2/subsystem/fpga",
            "hw/2.2/subsystem/fpga/kernel-modules/foo.c",
            true
        ));
        assert!(!is_vivado_fpga_file(
            "hw/2.2/subsystem/fpga",
            "hw/2.2/subsystem/fpga/src/regs.rdl",
            true
        ));
        assert!(!is_vivado_fpga_file(
            "hw/2.2/subsystem/fpga",
            "hw/2.2/subsystem/fpga/caliptra_build/runtime.pdi",
            true
        ));

        assert!(is_vivado_caliptra_rtl_blob(
            "src/soc_ifc/rtl/soc_ifc_top.sv",
            false
        ));
        assert!(!is_vivado_caliptra_rtl_blob(
            "src/spi_host/rtl/spi_host.sv",
            false
        ));
        assert!(!is_vivado_caliptra_rtl_blob(
            "src/ecc/rtl/ecc_ram_tdp_file.sv",
            false
        ));
        assert!(!is_vivado_caliptra_rtl_blob(
            "src/keyvault/rtl/kv_reg.sv",
            true
        ));
        assert!(is_vivado_caliptra_rtl_blob(
            "src/keyvault/rtl/kv_reg.sv",
            false
        ));
        assert!(!is_vivado_caliptra_rtl_blob(
            "src/soc_ifc/tb/soc_ifc_tb.sv",
            false
        ));
        assert!(is_vivado_caliptra_ss_blob(
            "src/riscv_core/veer_el2/tb/icache_macros.svh"
        ));
        assert!(is_vivado_caliptra_ss_blob(
            "src/fuse_ctrl/data/otp-img.2048.vmem"
        ));
        assert!(is_vivado_caliptra_ss_blob(
            "src/integration/testbench/prim_generic_otp.sv"
        ));
        assert!(is_vivado_caliptra_ss_blob("src/lc_ctrl/rtl/lc_ctrl.sv"));
        assert!(!is_vivado_caliptra_ss_blob("docs/architecture.md"));
        assert!(!is_vivado_caliptra_ss_blob("src/lc_ctrl/dv/tb.sv"));
        assert!(is_vivado_adams_bridge_blob("src/abr_top/rtl/abr_top.sv"));
        assert!(!is_vivado_adams_bridge_blob("src/abr_top/tb/abr_tb.sv"));
        assert!(is_vivado_i3c_or_usb2_blob("src/phy/usb2_phy.sv"));
        assert!(!is_vivado_i3c_or_usb2_blob("test/usb2_test.py"));
    }

    #[tokio::test]
    async fn push_matrix_direct_hash_filtering() {
        let tmp = TempDir::new().unwrap();
        let before = tmp.path().join("before");
        seed_all_releases_fs(&before);

        // Case 1: Only non-Vivado files change -> nothing selected.
        let non_vivado = tmp.path().join("non_vivado");
        copy_dir_recursive(&before, &non_vivado);
        write_file_tree(
            &non_vivado,
            &[
                ("hw/2.2/subsystem/fpga/README.md", "updated docs\n"),
                ("hw/2.2/subsystem/fpga/tests/test_new.py", "print('test')\n"),
                ("hw/2.2/subsystem/fpga/caliptra_build/tmp.xsa", "artifact\n"),
                ("hw/2.2/caliptra-ss/docs/subsys.md", "doc change\n"),
            ],
        );
        let matrix = compute_push_matrix(&non_vivado, Some(&before), None)
            .await
            .unwrap();
        assert!(matrix.is_empty(), "expected empty matrix, got {matrix:?}");

        // Case 2: caliptra-ss fuse_ctrl RTL changes -> only subsystem-2.2-segmented builds.
        let ss_only = tmp.path().join("ss_only");
        copy_dir_recursive(&before, &ss_only);
        write_file_tree(
            &ss_only,
            &[(
                "hw/2.2/caliptra-ss/src/fuse_ctrl/rtl/otp.sv",
                "module otp22; logic x; endmodule\n",
            )],
        );
        let variants: BTreeSet<Variant> = compute_push_matrix(&ss_only, Some(&before), None)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.variant)
            .collect();
        assert_eq!(variants, BTreeSet::from([Variant::Subsystem2_2Segmented]));

        // Case 3: spi_host in 2.2 caliptra-rtl is excluded by 1.x/2.x caliptra-rtl predicate.
        let spi_host_edit = tmp.path().join("spi_host");
        copy_dir_recursive(&before, &spi_host_edit);
        write_file_tree(
            &spi_host_edit,
            &[(
                "hw/2.2/caliptra-ss/third_party/caliptra-rtl/src/spi_host/rtl/spi.sv",
                "module spi22; logic v2; endmodule\n",
            )],
        );
        let spi_variants = compute_push_matrix(&spi_host_edit, Some(&before), None)
            .await
            .unwrap();
        assert!(spi_variants.is_empty());

        // Case 4: compiled RTL change in 2.2/caliptra-rtl builds both 2.2/core and 2.2/subsystem.
        let rtl_22 = tmp.path().join("rtl_22");
        copy_dir_recursive(&before, &rtl_22);
        write_file_tree(
            &rtl_22,
            &[(
                "hw/2.2/caliptra-ss/third_party/caliptra-rtl/src/soc_ifc/rtl/soc.sv",
                "module rtl22_v2; endmodule\n",
            )],
        );
        let rtl_variants: BTreeSet<Variant> = compute_push_matrix(&rtl_22, Some(&before), None)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.variant)
            .collect();
        assert_eq!(
            rtl_variants,
            BTreeSet::from([Variant::Core2_2Segmented, Variant::Subsystem2_2Segmented])
        );

        // Case 5: kv_reg.sv is excluded in 1.x Vivado builds -> no 1.x build triggered.
        let kv_10 = tmp.path().join("kv_10");
        copy_dir_recursive(&before, &kv_10);
        write_file_tree(
            &kv_10,
            &[(
                "hw/1.x/1.0/rtl/src/keyvault/rtl/kv_reg.sv",
                "module kv_reg_v2; endmodule\n",
            )],
        );
        let kv_variants = compute_push_matrix(&kv_10, Some(&before), None)
            .await
            .unwrap();
        assert!(kv_variants.is_empty());

        // Case 6: Uninitialized empty submodule dir under `after_root` errors clearly.
        let broken_after = tmp.path().join("broken_after");
        copy_dir_recursive(&before, &broken_after);
        fs::remove_dir_all(broken_after.join("hw/2.2/caliptra-ss/third_party/caliptra-rtl"))
            .unwrap();
        fs::create_dir_all(broken_after.join("hw/2.2/caliptra-ss/third_party/caliptra-rtl"))
            .unwrap();
        assert!(
            compute_push_matrix(&broken_after, Some(&before), None)
                .await
                .is_err()
        );
    }

    async fn spawn_mock_gcs(responses: HashMap<String, (u16, String, String)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let responses = responses.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path_and_query = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let path_only = path_and_query.split('?').next().unwrap_or("/");
                    let (status, ctype, body) = responses.get(path_only).cloned().unwrap_or((
                        404,
                        "text/plain".to_string(),
                        "not found".to_string(),
                    ));
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn push_matrix_skips_existing_manifests() {
        let tmp = TempDir::new().unwrap();
        let before = tmp.path().join("before");
        let after = tmp.path().join("after");
        seed_all_releases_fs(&before);
        copy_dir_recursive(&before, &after);

        // Modify four variants' FPGA files in `after`:
        // - core-2.0-segmented: published in GCS with matching input_hash -> skipped
        // - subsystem-2.0-segmented: published in GCS for another repo -> NOT skipped
        // - core-2.1-segmented: published in GCS without input_hash -> NOT skipped
        // - subsystem-2.2-segmented: published in GCS with stale input_hash -> NOT skipped
        write_file_tree(
            &after,
            &[
                (
                    "hw/2.0/core/fpga/fpga_configuration.tcl",
                    "# 2.0 core updated\n",
                ),
                (
                    "hw/2.0/subsystem/fpga/fpga_configuration.tcl",
                    "# 2.0 sub updated\n",
                ),
                (
                    "hw/2.1/core/fpga/fpga_configuration.tcl",
                    "# 2.1 core updated\n",
                ),
                (
                    "hw/2.2/subsystem/fpga/fpga_configuration.tcl",
                    "# 2.2 sub updated\n",
                ),
            ],
        );

        let core_20_hash = compute_variant_input_hash(&after, Variant::Core2_0Segmented.spec())
            .unwrap()
            .unwrap();

        let commit_core20 = "1111111111111111111111111111111111111111";
        let commit_other_repo = "2222222222222222222222222222222222222222";
        let commit_legacy = "3333333333333333333333333333333333333333";
        let commit_stale = "4444444444444444444444444444444444444444";

        let list_json = format!(
            "{{\"items\":[\
                {{\"name\":\"v1/{commit_core20}/core-2.0-segmented/manifest.toml\",\"timeCreated\":\"2026-11-22T01:00:00Z\"}},\
                {{\"name\":\"v1/{commit_other_repo}/subsystem-2.0-segmented/manifest.toml\",\"timeCreated\":\"2026-11-22T02:00:00Z\"}},\
                {{\"name\":\"v1/{commit_legacy}/core-2.1-segmented/manifest.toml\",\"timeCreated\":\"2026-11-22T03:00:00Z\"}},\
                {{\"name\":\"v1/{commit_stale}/subsystem-2.2-segmented/manifest.toml\",\"timeCreated\":\"2026-11-22T04:00:00Z\"}}\
            ]}}"
        );

        let make_manifest = |repo: &str, hw: &str, var: &str, sha: &str, hash: Option<&str>| {
            let hash_line = hash
                .map(|h| format!("input_hash = \"{h}\"\n"))
                .unwrap_or_default();
            format!(
                "schema_version = \"1\"\n\
                 repository = \"{repo}\"\n\
                 hw_major_version = \"{hw}\"\n\
                 target_branch = \"main\"\n\
                 caliptra_variant = \"{var}\"\n\
                 date = \"2026-11-22T00:00:00Z\"\n\
                 commit_hash = \"{sha}\"\n\
                 {hash_line}\
                 job_id = \"1\"\n\
                 segmented = true\n\
                 xsa_url = \"https://storage.googleapis.com/b/xsa\"\n\
                 xsa_hash = \"abc\"\n\
                 pdi_url = \"https://storage.googleapis.com/b/pdi\"\n\
                 pdi_hash = \"def\"\n"
            )
        };

        let mut routes = HashMap::new();
        routes.insert(
            "/storage/v1/b/test-bucket/o".to_string(),
            (200, "application/json".to_string(), list_json),
        );
        routes.insert(
            format!("/test-bucket/v1/{commit_core20}/core-2.0-segmented/manifest.toml"),
            (
                200,
                "text/plain".to_string(),
                make_manifest(
                    DEFAULT_GITHUB_REPOSITORY,
                    "2.0",
                    "core-2.0-segmented",
                    commit_core20,
                    Some(&core_20_hash),
                ),
            ),
        );
        routes.insert(
            format!("/test-bucket/v1/{commit_other_repo}/subsystem-2.0-segmented/manifest.toml"),
            (
                200,
                "text/plain".to_string(),
                make_manifest(
                    "chipsalliance/other-repo",
                    "2.0",
                    "subsystem-2.0-segmented",
                    commit_other_repo,
                    Some("any"),
                ),
            ),
        );
        routes.insert(
            format!("/test-bucket/v1/{commit_legacy}/core-2.1-segmented/manifest.toml"),
            (
                200,
                "text/plain".to_string(),
                make_manifest(
                    DEFAULT_GITHUB_REPOSITORY,
                    "2.1",
                    "core-2.1-segmented",
                    commit_legacy,
                    None,
                ),
            ),
        );
        routes.insert(
            format!("/test-bucket/v1/{commit_stale}/subsystem-2.2-segmented/manifest.toml"),
            (
                200,
                "text/plain".to_string(),
                make_manifest(
                    DEFAULT_GITHUB_REPOSITORY,
                    "2.2",
                    "subsystem-2.2-segmented",
                    commit_stale,
                    Some("0000000000000000"),
                ),
            ),
        );

        let base_url = spawn_mock_gcs(routes).await;
        let existing_cfg = ExistingConfig {
            bucket: "test-bucket".to_string(),
            api_base_url: base_url.clone(),
            download_base_url: base_url,
            repository: DEFAULT_GITHUB_REPOSITORY.to_string(),
        };

        let selected: BTreeSet<Variant> =
            compute_push_matrix(&after, Some(&before), Some(&existing_cfg))
                .await
                .unwrap()
                .into_iter()
                .map(|e| e.variant)
                .collect();

        assert_eq!(
            selected,
            BTreeSet::from([
                Variant::Subsystem2_0Segmented,
                Variant::Core2_1Segmented,
                Variant::Subsystem2_2Segmented,
            ])
        );

        // Without before_root (e.g. initial branch push), GCS input_hash still skips core-2.0-segmented.
        let selected_no_before: BTreeSet<Variant> =
            compute_push_matrix(&after, None, Some(&existing_cfg))
                .await
                .unwrap()
                .into_iter()
                .map(|e| e.variant)
                .collect();
        assert_eq!(selected_no_before.len(), 9);
        assert!(!selected_no_before.contains(&Variant::Core2_0Segmented));
    }
}
