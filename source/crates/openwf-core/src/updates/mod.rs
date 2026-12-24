//! Signed launcher release policy.
//!
//! The launcher treats GitHub as transport, not as an authority. A release is
//! authentic only when its exact `manifestJson` bytes verify under an embedded
//! Ed25519 public key and the authenticated fields pass this module's strict
//! product, platform, asset, and version policy.

mod manifest;
mod verify;

pub use manifest::{
    APP_UPDATE_SHA256_LENGTH, CHANNEL_STABLE, PLATFORM_WINDOWS_X64, PRODUCT_ID,
    RELEASE_MANIFEST_SCHEMA_VERSION, ReleaseAsset, ReleaseManifest, ReleaseVersion,
    SignedReleaseEnvelope, TrustedUpdateKey, TrustedUpdateKeyStatus, TrustedUpdateKeys,
    UpdateVerificationError,
};
pub use verify::{
    ReleaseAssessment, VerifiedRelease, evaluate_signed_release, verify_signed_release,
};
