//! `pgarbor bundle inspect` and `pgarbor bundle oci-manifest` handlers.
use crate::cli::{BundleInspectArgs, BundleOciManifestArgs};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;

use super::{
    hash_remaining, hash_remaining_labeled, hex_encode, open_and_read_manifest,
    open_and_read_manifest_hashed, BundleInspectReport, BundleOciReport, Sha256,
    BUNDLE_MEDIA_TYPE,
};

const OCI_EMPTY_CONFIG_DIGEST: &str =
    "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
const OCI_EMPTY_CONFIG_SIZE: u64 = 2;

// ----------------------------------------------------------------------------- inspect

pub(super) fn run_inspect(ctx: &mut Ctx, args: &BundleInspectArgs) -> CliResult<Exit> {
    let (mut file, manifest, bundle_bytes) = open_and_read_manifest(&args.bundle)?;
    let (actual_sha, _) = hash_remaining(&mut file)?;
    let digest_valid = actual_sha.eq_ignore_ascii_case(&manifest.sha256);

    let report = BundleInspectReport {
        path: args.bundle.display().to_string(),
        bundle_bytes,
        digest_valid,
        manifest,
    };
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&format!("bundle:      {}", report.path));
        ctx.out_line(&format!("format:      v{} ({})", report.manifest.format_version, report.manifest.media_type));
        if let Some(desc) = &report.manifest.description {
            ctx.out_line(&format!("description: {desc}"));
        }
        ctx.out_line(&format!(
            "size:        {} bytes (payload {} bytes)",
            report.bundle_bytes, report.manifest.payload_bytes
        ));
        ctx.out_line(&format!(
            "sha256:      {} ({})",
            report.manifest.sha256,
            if report.digest_valid { "valid" } else { "MISMATCH" }
        ));
        ctx.out_line(&format!("created:     {}", report.manifest.created_unix_ms));
        ctx.out_line(&format!("branches:    {}", report.manifest.branches.join(", ")));
        if report.manifest.tables.is_empty() {
            ctx.out_line("tables:      (none)");
        } else {
            ctx.out_line("tables:");
            for t in &report.manifest.tables {
                ctx.out_line(&format!("  {}.public.{}: {} rows", t.branch, t.table, t.rows));
            }
        }
    }
    if !digest_valid {
        return Err(CliError::new(
            Exit::CORRUPT,
            format!(
                "bundle SHA-256 mismatch: expected {}, got {actual_sha}",
                report.manifest.sha256
            ),
        ));
    }
    Ok(Exit::OK)
}

// ----------------------------------------------------------------------------- oci-manifest

pub(super) fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b':' | b'@' | b'+' | b'=' | b'-'))
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub(super) fn run_oci_manifest(ctx: &mut Ctx, args: &BundleOciManifestArgs) -> CliResult<Exit> {
    let reference = args.reference.trim();
    if reference.is_empty() || reference.contains(char::is_whitespace) {
        return Err(CliError::usage(
            "invalid --ref: expected REGISTRY/REPO:TAG with no whitespace",
        ));
    }
    let mut bundle_hasher = Sha256::new();
    let (mut file, bundle_manifest, header_len, expected_bundle_bytes) =
        open_and_read_manifest_hashed(&args.bundle, Some(&mut bundle_hasher))?;
    let (actual_payload_sha, payload_read) =
        hash_remaining_labeled(&mut file, "could not read bundle", Some(&mut bundle_hasher))?;
    let bundle_size = header_len
        .checked_add(payload_read)
        .ok_or_else(|| CliError::new(Exit::CORRUPT, "bundle size overflow"))?;
    if bundle_size != expected_bundle_bytes {
        return Err(CliError::new(
            Exit::CORRUPT,
            format!(
                "bundle size mismatch: expected {expected_bundle_bytes} bytes, read {bundle_size} bytes"
            ),
        ));
    }
    if !actual_payload_sha.eq_ignore_ascii_case(&bundle_manifest.sha256) {
        return Err(CliError::new(
            Exit::CORRUPT,
            format!(
                "bundle SHA-256 verification failed: expected {}, got {actual_payload_sha}",
                bundle_manifest.sha256
            ),
        ));
    }
    let bundle_sha = hex_encode(&bundle_hasher.finalize());
    let blob_digest = format!("sha256:{bundle_sha}");
    let title = args
        .bundle
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "database.pgabundle".to_string());

    let mut annotations = serde_json::Map::new();
    annotations.insert(
        "org.opencontainers.image.ref.name".to_string(),
        serde_json::Value::String(reference.to_string()),
    );
    annotations.insert(
        "io.pgarbor.bundle.format_version".to_string(),
        serde_json::Value::String(bundle_manifest.format_version.to_string()),
    );
    annotations.insert(
        "io.pgarbor.bundle.payload_sha256".to_string(),
        serde_json::Value::String(bundle_manifest.sha256.clone()),
    );
    annotations.insert(
        "io.pgarbor.bundle.payload_bytes".to_string(),
        serde_json::Value::String(bundle_manifest.payload_bytes.to_string()),
    );
    if let Some(desc) = &bundle_manifest.description {
        annotations.insert(
            "org.opencontainers.image.description".to_string(),
            serde_json::Value::String(desc.clone()),
        );
    }

    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "artifactType": BUNDLE_MEDIA_TYPE,
        "config": {
            "mediaType": "application/vnd.oci.empty.v1+json",
            "digest": OCI_EMPTY_CONFIG_DIGEST,
            "size": OCI_EMPTY_CONFIG_SIZE
        },
        "layers": [
            {
                "mediaType": BUNDLE_MEDIA_TYPE,
                "digest": blob_digest,
                "size": bundle_size,
                "annotations": {
                    "org.opencontainers.image.title": title
                }
            }
        ],
        "annotations": annotations
    });

    let ref_q = shell_quote(reference);
    let blob_arg_q = shell_quote(&format!("{}:{BUNDLE_MEDIA_TYPE}", args.bundle.display()));
    let oras_push = format!(
        "oras push --artifact-type {BUNDLE_MEDIA_TYPE} {ref_q} {blob_arg_q}"
    );
    let oras_pull = format!("oras pull {ref_q}");

    let report = BundleOciReport {
        reference: reference.to_string(),
        blob_digest,
        blob_size: bundle_size,
        oras_push,
        oras_pull,
        manifest,
    };

    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        let text = serde_json::to_string_pretty(&report.manifest)
            .map_err(|e| CliError::internal(format!("could not serialize OCI manifest: {e}")))?;
        ctx.out_line(&text);
        ctx.out_line("");
        ctx.out_line(&format!("# push: {}", report.oras_push));
        ctx.out_line(&format!("# pull: {}", report.oras_pull));
    }
    Ok(Exit::OK)
}
