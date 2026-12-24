use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;

use super::manifest::{
    RELEASE_MANIFEST_SCHEMA_VERSION, ReleaseManifest, ReleaseVersion, SignedReleaseEnvelope,
    TrustedUpdateKeys, UpdateVerificationError,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedRelease {
    pub manifest: ReleaseManifest,
    /// Exact signed UTF-8 payload; callers persist this rather than reserializing.
    pub manifest_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseAssessment {
    UpdateAvailable(VerifiedRelease),
    UpToDate(ReleaseManifest),
}

/// Verify signature and static policy, then classify against `current_version`.
///
/// Equal versions are only an informational "up to date" result and never
/// produce a downloadable [`VerifiedRelease`]. Older versions are rejected.
pub fn evaluate_signed_release(
    envelope: &SignedReleaseEnvelope,
    trusted_keys: &TrustedUpdateKeys,
    current_version: &str,
) -> Result<ReleaseAssessment, UpdateVerificationError> {
    if envelope.schema_version != RELEASE_MANIFEST_SCHEMA_VERSION {
        return Err(UpdateVerificationError::new(
            "envelope_schema_unsupported",
            format!(
                "Unsupported signed release envelope schema {}; expected {RELEASE_MANIFEST_SCHEMA_VERSION}.",
                envelope.schema_version
            ),
        ));
    }
    trusted_keys.validate()?;
    if trusted_keys.keys.is_empty() {
        return Err(UpdateVerificationError::new(
            "no_signing_keys_configured",
            "No launcher update signing keys are configured in this build, so no manifest can be trusted.",
        ));
    }
    let trusted = trusted_keys
        .keys
        .iter()
        .find(|key| key.key_id == envelope.key_id)
        .ok_or_else(|| {
            UpdateVerificationError::new(
                "unknown_signing_key",
                format!(
                    "Release manifest names unknown signing key {:?}.",
                    envelope.key_id
                ),
            )
        })?;
    let public_key = STANDARD
        .decode(trusted.public_key_base64.as_bytes())
        .map_err(|_| {
            UpdateVerificationError::new(
                "trusted_key_invalid",
                "Trusted public key is not valid base64.",
            )
        })?;
    let public_key: [u8; 32] = public_key.try_into().map_err(|_| {
        UpdateVerificationError::new(
            "trusted_key_invalid",
            "Trusted Ed25519 public key must be exactly 32 bytes.",
        )
    })?;
    let verifying_key = VerifyingKey::from_bytes(&public_key).map_err(|_| {
        UpdateVerificationError::new(
            "trusted_key_invalid",
            "Trusted public key is not a valid Ed25519 point.",
        )
    })?;
    let signature_bytes = STANDARD
        .decode(envelope.signature_base64.as_bytes())
        .map_err(|_| {
            UpdateVerificationError::new(
                "signature_encoding_invalid",
                "Release signature is not valid base64.",
            )
        })?;
    let signature_bytes: [u8; 64] = signature_bytes.try_into().map_err(|_| {
        UpdateVerificationError::new(
            "signature_encoding_invalid",
            "Ed25519 detached signature must decode to exactly 64 bytes.",
        )
    })?;
    let signature = Signature::from_bytes(&signature_bytes);
    verifying_key
        .verify_strict(envelope.manifest_json.as_bytes(), &signature)
        .map_err(|_| {
            UpdateVerificationError::new(
                "signature_invalid",
                "The release manifest signature is invalid for the exact signed bytes.",
            )
        })?;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ManifestSchemaHeader {
        schema_version: u32,
    }
    let header: ManifestSchemaHeader =
        serde_json::from_str(&envelope.manifest_json).map_err(|error| {
            UpdateVerificationError::new(
                "manifest_json_invalid",
                format!("Signed release manifest JSON is invalid: {error}"),
            )
        })?;
    if header.schema_version != RELEASE_MANIFEST_SCHEMA_VERSION {
        return Err(UpdateVerificationError::new(
            "manifest_schema_unsupported",
            format!(
                "Unsupported release manifest schema {}; expected {RELEASE_MANIFEST_SCHEMA_VERSION}.",
                header.schema_version
            ),
        ));
    }
    let manifest: ReleaseManifest =
        serde_json::from_str(&envelope.manifest_json).map_err(|error| {
            UpdateVerificationError::new(
                "manifest_json_invalid",
                format!("Signed release manifest JSON is invalid: {error}"),
            )
        })?;
    manifest.validate_static()?;
    let current = ReleaseVersion::parse(current_version).map_err(|_| {
        UpdateVerificationError::new(
            "current_version_invalid",
            format!("Current launcher version {current_version:?} is not strict X.Y.Z semver."),
        )
    })?;
    let offered = ReleaseVersion::parse(&manifest.version).map_err(|_| {
        UpdateVerificationError::new(
            "manifest_version_invalid",
            "Signed release manifest version is invalid.",
        )
    })?;
    if offered < current {
        return Err(UpdateVerificationError::new(
            "version_downgrade_rejected",
            format!(
                "Signed release {} is older than current version {current}; downgrades are not allowed.",
                manifest.version
            ),
        ));
    }
    if offered == current {
        return Ok(ReleaseAssessment::UpToDate(manifest));
    }
    Ok(ReleaseAssessment::UpdateAvailable(VerifiedRelease {
        manifest_json: envelope.manifest_json.clone(),
        manifest,
    }))
}

/// Strict updater authorization: only a newer, validly signed release returns.
///
/// Same-version manifests are rejected as replays, and older versions as
/// downgrades. Callers that only need to report "up to date" use
/// [`evaluate_signed_release`], which never returns a download capability for
/// an equal version.
pub fn verify_signed_release(
    envelope: &SignedReleaseEnvelope,
    trusted_keys: &TrustedUpdateKeys,
    current_version: &str,
) -> Result<VerifiedRelease, UpdateVerificationError> {
    match evaluate_signed_release(envelope, trusted_keys, current_version)? {
        ReleaseAssessment::UpdateAvailable(release) => Ok(release),
        ReleaseAssessment::UpToDate(manifest) => Err(UpdateVerificationError::new(
            "release_version_not_newer",
            format!(
                "Signed release {} is not newer than the running launcher; same-version replay is refused.",
                manifest.version
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;
    use url::Url;

    use super::{ReleaseAssessment, evaluate_signed_release, verify_signed_release};
    use crate::updates::{
        ReleaseAsset, ReleaseManifest, SignedReleaseEnvelope, TrustedUpdateKey,
        TrustedUpdateKeyStatus, TrustedUpdateKeys, UpdateVerificationError,
    };

    fn signing_key() -> SigningKey {
        SigningKey::from_bytes(&[7_u8; 32])
    }

    fn trusted_keys() -> TrustedUpdateKeys {
        TrustedUpdateKeys {
            keys: vec![TrustedUpdateKey {
                key_id: "test-release-key".to_owned(),
                public_key_base64: STANDARD.encode(signing_key().verifying_key().to_bytes()),
                status: TrustedUpdateKeyStatus::Active,
            }],
        }
    }

    fn manifest() -> ReleaseManifest {
        ReleaseManifest {
            schema_version: 1,
            product: "openwf-launcher".to_owned(),
            channel: "stable".to_owned(),
            version: "0.2.0".to_owned(),
            published_at: "2026-12-22T12:00:00Z".to_owned(),
            release_notes: "Signed launcher update.".to_owned(),
            min_windows_version: Some("10.0.17763".to_owned()),
            asset: ReleaseAsset {
                platform: "windows-x64".to_owned(),
                file_name: "OpenWF-Launcher.exe".to_owned(),
                url: "https://github.com/andomort/OpenWF-Launcher/releases/download/v0.2.0/OpenWF-Launcher.exe".to_owned(),
                size_bytes: 123_456,
                sha256: "ab".repeat(32),
            },
        }
    }

    fn encode_envelope(manifest: &ReleaseManifest) -> SignedReleaseEnvelope {
        // Pretty JSON is intentional: the verifier must use these exact bytes,
        // never a newly serialized compact/pretty representation.
        let manifest_json = serde_json::to_string_pretty(manifest).unwrap();
        let signature = signing_key().sign(manifest_json.as_bytes());
        SignedReleaseEnvelope {
            schema_version: 1,
            key_id: "test-release-key".to_owned(),
            signature_base64: STANDARD.encode(signature.to_bytes()),
            manifest_json,
        }
    }

    fn reject(
        manifest: &ReleaseManifest,
        keys: &TrustedUpdateKeys,
        current: &str,
    ) -> UpdateVerificationError {
        verify_signed_release(&encode_envelope(manifest), keys, current).unwrap_err()
    }

    #[test]
    fn ed25519_signed_manifest_verifies_and_survives_envelope_json_round_trip() {
        let envelope = encode_envelope(&manifest());
        let serialized = serde_json::to_string(&envelope).unwrap();
        let restored: SignedReleaseEnvelope = serde_json::from_str(&serialized).unwrap();
        let verified = verify_signed_release(&restored, &trusted_keys(), "0.1.0").unwrap();
        assert_eq!(verified.manifest, manifest());
        assert_eq!(verified.manifest_json, envelope.manifest_json);
        let assessment = evaluate_signed_release(&restored, &trusted_keys(), "0.1.0").unwrap();
        assert!(matches!(assessment, ReleaseAssessment::UpdateAvailable(_)));
    }

    #[test]
    fn tampered_manifest_or_reformatted_bytes_fail_signature_verification() {
        let mut envelope = encode_envelope(&manifest());
        envelope.manifest_json = envelope
            .manifest_json
            .replace("Signed launcher update.", "Signed launcher updatE.");
        assert_eq!(
            verify_signed_release(&envelope, &trusted_keys(), "0.1.0")
                .unwrap_err()
                .code,
            "signature_invalid"
        );

        let clean = encode_envelope(&manifest());
        let reserialized = serde_json::to_string(&manifest()).unwrap();
        let reformatted = SignedReleaseEnvelope {
            manifest_json: reserialized,
            ..clean
        };
        assert_eq!(
            verify_signed_release(&reformatted, &trusted_keys(), "0.1.0")
                .unwrap_err()
                .code,
            "signature_invalid"
        );
    }

    #[test]
    fn wrong_unknown_and_malformed_keys_or_signatures_are_rejected() {
        let envelope = encode_envelope(&manifest());
        let mut unknown = envelope.clone();
        unknown.key_id = "another-key".to_owned();
        assert_eq!(
            verify_signed_release(&unknown, &trusted_keys(), "0.1.0")
                .unwrap_err()
                .code,
            "unknown_signing_key"
        );

        let other = SigningKey::from_bytes(&[9_u8; 32]);
        let wrong_keys = TrustedUpdateKeys {
            keys: vec![TrustedUpdateKey {
                key_id: "test-release-key".to_owned(),
                public_key_base64: STANDARD.encode(other.verifying_key().to_bytes()),
                status: TrustedUpdateKeyStatus::Retiring,
            }],
        };
        assert_eq!(
            verify_signed_release(&envelope, &wrong_keys, "0.1.0")
                .unwrap_err()
                .code,
            "signature_invalid"
        );

        let mut short = envelope.clone();
        short.signature_base64 = STANDARD.encode([0_u8; 63]);
        assert_eq!(
            verify_signed_release(&short, &trusted_keys(), "0.1.0")
                .unwrap_err()
                .code,
            "signature_encoding_invalid"
        );
        let mut malformed = envelope;
        malformed.signature_base64 = "%%%not-base64%%%".to_owned();
        assert_eq!(
            verify_signed_release(&malformed, &trusted_keys(), "0.1.0")
                .unwrap_err()
                .code,
            "signature_encoding_invalid"
        );
    }

    #[test]
    fn empty_keyset_and_invalid_key_resource_fail_closed() {
        let envelope = encode_envelope(&manifest());
        let empty = TrustedUpdateKeys { keys: Vec::new() };
        let error =
            verify_signed_release(&envelope, &empty, "0.1.0").expect_err("empty policy must fail");
        assert_eq!(error.code, "no_signing_keys_configured");

        let parsed = TrustedUpdateKeys::parse(r#"{"keys":[]}"#).unwrap();
        assert!(parsed.keys.is_empty());
        assert!(TrustedUpdateKeys::parse(r#"{"keys":[],"extra":true}"#).is_err());
        assert!(
            TrustedUpdateKeys::parse(
                r#"{"keys":[{"keyId":"a","publicKeyBase64":"AAAA","status":"active"}]}"#
            )
            .is_err()
        );
        let duplicate = format!(
            r#"{{"keys":[{{"keyId":"same","publicKeyBase64":"{}","status":"active"}},{{"keyId":"same","publicKeyBase64":"{}","status":"retiring"}}]}}"#,
            STANDARD.encode(signing_key().verifying_key().to_bytes()),
            STANDARD.encode(signing_key().verifying_key().to_bytes())
        );
        assert!(TrustedUpdateKeys::parse(&duplicate).is_err());
    }

    #[test]
    fn downgrade_and_same_version_replay_are_rejected() {
        let mut older = manifest();
        older.version = "0.1.0".to_owned();
        let envelope = encode_envelope(&older);
        assert_eq!(
            verify_signed_release(&envelope, &trusted_keys(), "0.2.0")
                .unwrap_err()
                .code,
            "version_downgrade_rejected"
        );
        let current = manifest();
        let current_envelope = encode_envelope(&current);
        assert_eq!(
            verify_signed_release(&current_envelope, &trusted_keys(), "0.2.0")
                .unwrap_err()
                .code,
            "release_version_not_newer"
        );
        let assessment =
            evaluate_signed_release(&current_envelope, &trusted_keys(), "0.2.0").unwrap();
        assert!(matches!(assessment, ReleaseAssessment::UpToDate(_)));
        assert_eq!(
            reject(&current, &trusted_keys(), "0.2.0").code,
            "release_version_not_newer"
        );
        let mut newer_than_001 = manifest();
        newer_than_001.version = "0.10.0".to_owned();
        assert!(
            verify_signed_release(&encode_envelope(&newer_than_001), &trusted_keys(), "0.9.9")
                .is_ok()
        );
    }

    #[test]
    fn product_platform_channel_timestamp_size_digest_and_url_policy_are_enforced() {
        let keys = trusted_keys();
        type ManifestMutation = Box<dyn Fn(&mut ReleaseManifest)>;
        let cases: Vec<(ManifestMutation, &str)> = vec![
            (
                Box::new(|m| m.product = "other".to_owned()),
                "manifest_product_mismatch",
            ),
            (
                Box::new(|m| m.channel = "nightly".to_owned()),
                "manifest_channel_unsupported",
            ),
            (
                Box::new(|m| m.version = "v0.2.0".to_owned()),
                "manifest_version_invalid",
            ),
            (
                Box::new(|m| m.published_at = "yesterday".to_owned()),
                "manifest_published_at_invalid",
            ),
            (
                Box::new(|m| m.asset.platform = "linux-x64".to_owned()),
                "manifest_platform_mismatch",
            ),
            (
                Box::new(|m| m.asset.url = "http://github.com/OpenWF.exe".to_owned()),
                "manifest_asset_url_invalid",
            ),
            (
                Box::new(|m| m.asset.url = "https://example.invalid/OpenWF.exe".to_owned()),
                "manifest_asset_url_invalid",
            ),
            (
                Box::new(|m| m.asset.url = "https://raw.githubusercontent.com/a/b".to_owned()),
                "manifest_asset_url_invalid",
            ),
            (
                Box::new(|m| m.asset.size_bytes = 0),
                "manifest_asset_size_invalid",
            ),
            (
                Box::new(|m| m.asset.sha256 = "abcd".to_owned()),
                "manifest_sha256_invalid",
            ),
            (
                Box::new(|m| m.asset.sha256 = "zz".repeat(32)),
                "manifest_sha256_invalid",
            ),
            (
                Box::new(|m| m.asset.file_name = "../OpenWF.exe".to_owned()),
                "manifest_asset_filename_invalid",
            ),
        ];
        for (mutate, expected) in cases {
            let mut candidate = manifest();
            mutate(&mut candidate);
            let error = reject(&candidate, &keys, "0.1.0");
            assert_eq!(error.code, expected, "{}", error.message);
        }
    }

    #[test]
    fn signed_unknown_fields_and_wrong_envelope_schema_are_rejected() {
        let keys = trusted_keys();
        let mut value = serde_json::to_value(manifest()).unwrap();
        value["unexpected"] = json!(true);
        let exact = serde_json::to_string(&value).unwrap();
        let envelope = SignedReleaseEnvelope {
            schema_version: 1,
            key_id: "test-release-key".to_owned(),
            signature_base64: STANDARD.encode(signing_key().sign(exact.as_bytes()).to_bytes()),
            manifest_json: exact,
        };
        assert_eq!(
            verify_signed_release(&envelope, &keys, "0.1.0")
                .unwrap_err()
                .code,
            "manifest_json_invalid"
        );
        let mut wrong_envelope = encode_envelope(&manifest());
        wrong_envelope.schema_version = 2;
        assert_eq!(
            verify_signed_release(&wrong_envelope, &keys, "0.1.0")
                .unwrap_err()
                .code,
            "envelope_schema_unsupported"
        );
        let mut wrong_manifest = manifest();
        wrong_manifest.schema_version = 2;
        assert_eq!(
            reject(&wrong_manifest, &keys, "0.1.0").code,
            "manifest_schema_unsupported"
        );
        let mut future_shape = serde_json::to_value(manifest()).unwrap();
        future_shape["schemaVersion"] = json!(2);
        future_shape["newField"] = json!("introduced by a newer release schema");
        let future_json = serde_json::to_string(&future_shape).unwrap();
        let future_envelope = SignedReleaseEnvelope {
            schema_version: 1,
            key_id: "test-release-key".to_owned(),
            signature_base64: STANDARD
                .encode(signing_key().sign(future_json.as_bytes()).to_bytes()),
            manifest_json: future_json,
        };
        assert_eq!(
            verify_signed_release(&future_envelope, &keys, "0.1.0")
                .unwrap_err()
                .code,
            "manifest_schema_unsupported"
        );
        assert!(Url::parse("https://github.com/").is_ok());
    }
}
