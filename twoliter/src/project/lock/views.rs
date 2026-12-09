use anyhow::{bail, ensure, Context, Result};
use oci_cli_wrapper::DockerArchitecture;
use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};

#[derive(Deserialize, Debug)]
pub(crate) struct ManifestListView {
    manifests: Vec<ManifestView>,
}

impl ManifestListView {
    pub fn runtime_manifests(&self) -> Result<Vec<RuntimeManifest<'_>>> {
        let mut runtimes: Vec<RuntimeManifest<'_>> = Vec::new();
        for manifest in &self.manifests {
            if manifest
                .annotations
                .get("vnd.docker.reference.type")
                .is_some_and(|kind| kind == "attestation-manifest")
            {
                continue;
            }
            match manifest.media_type.as_str() {
                "application/vnd.docker.distribution.manifest.v2+json"
                | "application/vnd.oci.image.manifest.v1+json" => {}
                // OCI indexes allow artifacts with media types the reader does not recognize.
                _ => continue,
            }

            let platform = manifest
                .platform
                .as_ref()
                .with_context(|| format!("missing platform for runtime '{}'", manifest.digest))?;
            ensure!(
                platform.os == "linux",
                "unsupported runtime OS '{}' for '{}'",
                platform.os,
                manifest.digest
            );
            let (architecture, baseline_variant) = match platform.architecture.as_str() {
                "amd64" => (DockerArchitecture::Amd64, "v1"),
                "arm64" => (DockerArchitecture::Arm64, "v8"),
                other => bail!(
                    "unsupported runtime architecture '{other}' for '{}'",
                    manifest.digest
                ),
            };
            if let Some(variant) = &platform.variant {
                ensure!(
                    variant == baseline_variant,
                    "unsupported runtime variant '{variant}' for architecture '{architecture}' in '{}'",
                    manifest.digest
                );
            }
            if let Some(previous) = runtimes
                .iter()
                .find(|runtime| runtime.architecture == architecture)
            {
                bail!(
                    "multiple runtime manifests for architecture '{architecture}': '{}' and '{}'",
                    previous.manifest.digest,
                    manifest.digest
                );
            }
            runtimes.push(RuntimeManifest {
                manifest,
                architecture,
            });
        }
        ensure!(
            !runtimes.is_empty(),
            "no supported runtime manifests in index"
        );
        Ok(runtimes)
    }

    pub fn runtime_for(&self, architecture: DockerArchitecture) -> Result<&ManifestView> {
        self.runtime_manifests()?
            .into_iter()
            .find(|runtime| runtime.architecture == architecture)
            .map(|runtime| runtime.manifest)
            .with_context(|| format!("no runtime manifest for architecture '{architecture}'"))
    }
}

#[derive(Debug)]
pub(crate) struct RuntimeManifest<'a> {
    pub manifest: &'a ManifestView,
    architecture: DockerArchitecture,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManifestView {
    pub digest: String,
    media_type: String,
    size: u64,
    platform: Option<Platform>,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
struct Platform {
    architecture: String,
    os: String,
    variant: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct IndexView {
    manifests: Vec<ManifestView>,
}

impl IndexView {
    pub fn manifest_for_digest(&self, digest: &str) -> Result<&ManifestView> {
        let mut matches = self
            .manifests
            .iter()
            .filter(|manifest| manifest.digest == digest);
        let manifest = matches.next().with_context(|| {
            format!("no manifest for requested digest '{digest}' in OCI archive")
        })?;
        ensure!(
            matches.next().is_none(),
            "multiple manifests for requested digest '{digest}' in OCI archive"
        );
        Ok(manifest)
    }
}

#[derive(Deserialize, Debug)]
pub(crate) struct ManifestLayoutView {
    pub layers: Vec<Layer>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Layer {
    pub digest: ContainerDigest,
}

#[derive(Debug)]
pub(crate) struct ContainerDigest(String);

impl<'de> Deserialize<'de> for ContainerDigest {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let digest = String::deserialize(deserializer)?;
        if !digest.starts_with("sha256:") {
            return Err(D::Error::custom(format!(
                "invalid digest detected in layer: {digest}"
            )));
        };
        Ok(Self(digest))
    }
}

impl Display for ContainerDigest {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.as_str())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use serde_json::{json, Value};
    use test_case::test_case;

    fn runtime(architecture: &str, digest: &str) -> Value {
        json!({
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": digest,
            "size": 671,
            "platform": {"architecture": architecture, "os": "linux"}
        })
    }

    fn manifest_list(manifests: Vec<Value>) -> ManifestListView {
        serde_json::from_value(json!({"manifests": manifests})).unwrap()
    }

    #[test_case(false; "runtime first")]
    #[test_case(true; "attestation first")]
    fn selects_runtime_from_original_attestation_index(reverse: bool) {
        let mut list: ManifestListView =
            serde_json::from_str(include_str!("fixtures/attestation-index.json")).unwrap();
        if reverse {
            list.manifests.reverse();
        }
        let runtime = list.runtime_for(DockerArchitecture::Amd64).unwrap();
        assert_eq!(
            runtime.digest,
            "sha256:b95c456e7dc22e312c1aab38ea1862bc597ce7387e2a0e4bef7cf54cf7a75647"
        );
        assert_eq!(list.runtime_manifests().unwrap().len(), 1);
    }

    #[test_case("amd64", None, DockerArchitecture::Amd64; "amd64 unspecified variant")]
    #[test_case("amd64", Some("v1"), DockerArchitecture::Amd64; "amd64 baseline variant")]
    #[test_case("arm64", None, DockerArchitecture::Arm64; "arm64 unspecified variant")]
    #[test_case("arm64", Some("v8"), DockerArchitecture::Arm64; "arm64 baseline variant")]
    fn selects_supported_platform(
        architecture: &str,
        variant: Option<&str>,
        requested: DockerArchitecture,
    ) {
        let mut manifest = runtime(architecture, "sha256:runtime");
        if let Some(variant) = variant {
            manifest["platform"]["variant"] = json!(variant);
        }
        let list = manifest_list(vec![manifest]);
        assert_eq!(
            list.runtime_for(requested).unwrap().digest,
            "sha256:runtime"
        );
    }

    #[test]
    fn selects_both_runtime_architectures() {
        let list = manifest_list(vec![
            runtime("arm64", "sha256:arm"),
            runtime("amd64", "sha256:amd"),
        ]);
        assert_eq!(
            list.runtime_for(DockerArchitecture::Amd64).unwrap().digest,
            "sha256:amd"
        );
        assert_eq!(
            list.runtime_for(DockerArchitecture::Arm64).unwrap().digest,
            "sha256:arm"
        );
    }

    #[test]
    fn retains_attestation_platform_and_extension_metadata() {
        let mut descriptor = runtime("unknown-architecture", "sha256:attestation");
        descriptor["platform"] = json!({
            "architecture": "unknown-architecture",
            "os": "unknown-os",
            "variant": "future-variant",
            "os.version": "extension-version",
            "features": ["extension-feature"]
        });
        descriptor["annotations"] = json!({
            "vnd.docker.reference.type": "attestation-manifest",
            "vnd.docker.reference.digest": "sha256:runtime",
            "example.test/annotation": "retained"
        });
        descriptor["artifactType"] = json!("application/example");
        descriptor["urls"] = json!(["https://example.test/descriptor"]);
        let list = manifest_list(vec![descriptor.clone(), runtime("amd64", "sha256:runtime")]);
        list.runtime_for(DockerArchitecture::Amd64).unwrap();
        assert_eq!(
            serde_json::to_value(&list.manifests[0]).unwrap(),
            descriptor
        );
    }

    #[test]
    fn excludes_explicit_attestations_before_platform_validation() {
        let mut descriptor = runtime("amd64", "sha256:attestation");
        descriptor["annotations"] = json!({"vnd.docker.reference.type": "attestation-manifest"});
        descriptor.as_object_mut().unwrap().remove("platform");
        let list = manifest_list(vec![descriptor, runtime("amd64", "sha256:runtime")]);
        assert_eq!(
            list.runtime_for(DockerArchitecture::Amd64).unwrap().digest,
            "sha256:runtime"
        );
    }

    #[test_case("application/vnd.oci.image.manifest.v1+json"; "oci image")]
    #[test_case("application/vnd.docker.distribution.manifest.v2+json"; "docker image")]
    fn recognizes_runtime_media_types(media_type: &str) {
        let mut descriptor = runtime("amd64", "sha256:runtime");
        descriptor["mediaType"] = json!(media_type);
        let list = manifest_list(vec![descriptor]);
        assert_eq!(
            list.runtime_for(DockerArchitecture::Amd64).unwrap().digest,
            "sha256:runtime"
        );
    }

    #[test]
    fn retains_and_excludes_unrecognized_media_types() {
        let mut artifact = runtime("future-architecture", "sha256:artifact");
        artifact["mediaType"] = json!("application/example");
        artifact.as_object_mut().unwrap().remove("platform");
        let list = manifest_list(vec![artifact, runtime("amd64", "sha256:runtime")]);
        assert_eq!(list.manifests[0].media_type, "application/example");
        assert_eq!(
            list.runtime_for(DockerArchitecture::Amd64).unwrap().digest,
            "sha256:runtime"
        );
    }

    #[test_case("unknown", "linux", None; "unknown architecture")]
    #[test_case("x86_64", "linux", None; "amd64 command line alias")]
    #[test_case("aarch64", "linux", None; "arm64 command line alias")]
    #[test_case("amd64", "windows", None; "unsupported os")]
    #[test_case("amd64", "linux", Some("v2"); "newer amd64 variant")]
    #[test_case("amd64", "linux", Some("v8"); "arm64 variant on amd64")]
    #[test_case("arm64", "linux", Some("v9"); "newer arm64 variant")]
    #[test_case("arm64", "linux", Some(""); "empty variant")]
    fn rejects_unsupported_runtime(architecture: &str, os: &str, variant: Option<&str>) {
        let mut descriptor = runtime(architecture, "sha256:unsupported");
        descriptor["platform"]["os"] = json!(os);
        descriptor["platform"]["variant"] = json!(variant);
        let list = manifest_list(vec![runtime("amd64", "sha256:valid"), descriptor]);
        assert!(list.runtime_for(DockerArchitecture::Amd64).is_err());
    }

    #[test]
    fn rejects_runtime_without_platform() {
        let mut descriptor = runtime("amd64", "sha256:runtime");
        descriptor.as_object_mut().unwrap().remove("platform");
        assert!(manifest_list(vec![descriptor]).runtime_manifests().is_err());
    }

    #[test]
    fn rejects_unknown_platform_without_explicit_attestation_marker() {
        let mut descriptor = runtime("unknown", "sha256:runtime");
        descriptor["annotations"] = json!({"vnd.docker.reference.type": "other-artifact"});
        assert!(manifest_list(vec![descriptor]).runtime_manifests().is_err());
    }

    #[test_case("mediaType"; "missing media type")]
    #[test_case("digest"; "missing digest")]
    #[test_case("size"; "missing size")]
    fn requires_descriptor_fields(field: &str) {
        let mut descriptor = runtime("amd64", "sha256:runtime");
        descriptor.as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<ManifestView>(descriptor).is_err());
    }

    #[test_case("architecture", None; "missing architecture")]
    #[test_case("os", None; "missing os")]
    #[test_case("architecture", Some(json!(42)); "non-string architecture")]
    #[test_case("os", Some(json!([])); "non-string os")]
    #[test_case("variant", Some(json!(42)); "non-string variant")]
    fn rejects_malformed_platform_fields(field: &str, value: Option<Value>) {
        let mut descriptor = runtime("amd64", "sha256:runtime");
        if let Some(value) = value {
            descriptor["platform"][field] = value;
        } else {
            descriptor["platform"]
                .as_object_mut()
                .unwrap()
                .remove(field);
        }
        assert!(serde_json::from_value::<ManifestView>(descriptor).is_err());
    }

    #[test_case("sha256:first", None; "duplicate digest")]
    #[test_case("sha256:second", None; "different digests")]
    #[test_case("sha256:first", Some("v1"); "duplicate digest with explicit baseline variant")]
    #[test_case("sha256:second", Some("v1"); "different digests with explicit baseline variant")]
    fn rejects_duplicate_runtime_architectures(second_digest: &str, variant: Option<&str>) {
        let mut second = runtime("amd64", second_digest);
        second["platform"]["variant"] = json!(variant);
        let list = manifest_list(vec![runtime("amd64", "sha256:first"), second]);
        let error = list.runtime_manifests().unwrap_err().to_string();
        assert!(error.contains("sha256:first") && error.contains(second_digest));
    }

    #[test]
    fn rejects_empty_and_attestation_only_indexes() {
        assert!(manifest_list(vec![]).runtime_manifests().is_err());
        let mut list: ManifestListView =
            serde_json::from_str(include_str!("fixtures/attestation-index.json")).unwrap();
        list.manifests.remove(0);
        assert!(list.runtime_manifests().is_err());
    }

    #[test]
    fn rejects_missing_requested_architecture() {
        assert!(manifest_list(vec![runtime("amd64", "sha256:runtime")])
            .runtime_for(DockerArchitecture::Arm64)
            .is_err());
    }

    #[test_case(0; "requested digest missing")]
    #[test_case(2; "requested digest duplicated")]
    fn rejects_archive_without_unique_requested_digest(copies: usize) {
        let manifests = vec![runtime("amd64", "sha256:requested"); copies];
        let index: IndexView = serde_json::from_value(json!({"manifests": manifests})).unwrap();
        assert!(index.manifest_for_digest("sha256:requested").is_err());
    }

    #[test]
    fn selects_platformless_archive_descriptor_by_requested_digest() {
        let mut requested = runtime("amd64", "sha256:requested");
        requested.as_object_mut().unwrap().remove("platform");
        let index: IndexView = serde_json::from_value(json!({
            "manifests": [runtime("amd64", "sha256:unrelated"), requested]
        }))
        .unwrap();
        assert_eq!(
            index
                .manifest_for_digest("sha256:requested")
                .unwrap()
                .digest,
            "sha256:requested"
        );
    }
}
