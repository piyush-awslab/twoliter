use super::archive::OCIArchive;
use super::views::ManifestListView;
use crate::common::fs::create_dir_all;
use crate::compatibility::SUPPORTED_KIT_METADATA_VERSION;
use crate::project::{Image, ProjectImage, ValidIdentifier, VendedArtifact};
use anyhow::{bail, Context, Result};
use base64::Engine;
use futures::{pin_mut, stream, StreamExt, TryStreamExt};
use log::trace;
use oci_cli_wrapper::{ConfigView, DockerArchitecture, ImageTool};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::fmt::{Debug, Display, Formatter};
use std::path::Path;
use tracing::{debug, error, info, instrument};

/// The OCI config label prefix to which the supported kit metadata version is appended.
///
/// Kit metadata is embedded in the OCI image under this label.
const KIT_METADATA_LABEL_PREFIX: &str = "dev.bottlerocket.kit.";

pub fn supported_kit_metadata_label() -> String {
    format!("{KIT_METADATA_LABEL_PREFIX}{SUPPORTED_KIT_METADATA_VERSION}")
}

/// Represents a locked dependency on an image
#[derive(Debug, Clone, Eq, Ord, PartialOrd, Serialize, Deserialize)]
pub(crate) struct LockedImage {
    /// The name of the dependency
    pub name: ValidIdentifier,
    /// The version of the dependency
    pub version: Version,
    /// The vendor this dependency came from
    pub vendor: ValidIdentifier,
    /// The resolved image uri of the dependency
    pub source: String,
    /// The digest of the image
    pub digest: String,
}

impl PartialEq for LockedImage {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source && self.digest == other.digest
    }
}

impl Display for LockedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_fmt(format_args!(
            "{}-{}@{} ({})",
            self.name, self.version, self.vendor, self.source,
        ))
    }
}

impl VendedArtifact for LockedImage {
    fn artifact_name(&self) -> &ValidIdentifier {
        &self.name
    }

    fn vendor_name(&self) -> &ValidIdentifier {
        &self.vendor
    }

    fn version(&self) -> &Version {
        &self.version
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageMetadata {
    /// The name of the kit
    #[expect(dead_code)]
    pub name: String,
    /// The version of the kit
    #[expect(dead_code)]
    pub version: Version,
    /// The required sdk of the kit,
    pub sdk: Image,
    /// Any dependent kits
    #[serde(rename = "kit")]
    pub kits: Vec<Image>,
}

impl TryFrom<EncodedKitMetadata> for ImageMetadata {
    type Error = anyhow::Error;

    fn try_from(value: EncodedKitMetadata) -> Result<Self, Self::Error> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(value.0)
            .context("failed to decode kit metadata as base64")?;
        serde_json::from_slice(bytes.as_slice()).context("failed to parse kit metadata json")
    }
}

/// Encoded kit metadata, which is embedded in a label of the OCI image config.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct EncodedKitMetadata(String);

impl EncodedKitMetadata {
    #[instrument(level = "trace")]
    async fn try_from_image(image_uri: &str, image_tool: &ImageTool) -> Result<Self> {
        tracing::trace!(image_uri, "Extracting kit metadata from OCI image config");
        let config = image_tool.get_config(image_uri).await?;
        let kit_metadata = EncodedKitMetadata(Self::extract_encoded_kit_metadata(&config)?);

        tracing::trace!(
            image_uri,
            image_config = ?config,
            ?kit_metadata,
            "Kit metadata retrieved from image config"
        );

        Ok(kit_metadata)
    }

    fn extract_encoded_kit_metadata(oci_config: &ConfigView) -> Result<String> {
        let encoded_metadata = oci_config
            .labels
            .get(supported_kit_metadata_label().as_str());

        match encoded_metadata {
            Some(encoded_metadata) => Ok(encoded_metadata.to_owned()),
            None => {
                if let Some(kit_label) = oci_config
                    .labels
                    .keys()
                    .find(|label| label.starts_with(KIT_METADATA_LABEL_PREFIX))
                {
                    let kit_version = kit_label.trim_start_matches(KIT_METADATA_LABEL_PREFIX);
                    let meta_relation =
                        Self::compare_version_strs(kit_version, SUPPORTED_KIT_METADATA_VERSION);

                    bail!(
                        "kit appears to be built with metadata version '{kit_version}', possibly by \
                        {meta_relation} version of twoliter with unsupported incompatibilities. \
                        This version of twoliter supports metadata version \
                        '{SUPPORTED_KIT_METADATA_VERSION}'.",
                    )
                } else {
                    bail!("no metadata stored on image, this image appears not to be a kit")
                }
            }
        }
    }

    /// Compare's kit metadata versions in english. Intended to be used in error messages.
    fn compare_version_strs(lhs: &str, rhs: &str) -> &'static str {
        let lhs: Result<u64, _> = lhs.trim_start_matches('v').parse();
        let rhs = rhs.trim_start_matches('v').parse();

        match (lhs, rhs) {
            (Ok(lhs), Ok(rhs)) => {
                if lhs < rhs {
                    "an older"
                } else {
                    "a newer"
                }
            }
            _ => "a different",
        }
    }

    /// Infallible method to provide debugging insights into encoded `ImageMetadata`
    ///
    /// Shows a `Debug` view of the encoded `ImageMetadata` if possible, otherwise shows
    /// the encoded form.
    fn try_debug_image_metadata(&self) -> String {
        self.debug_image_metadata().unwrap_or_else(|| {
            format!("<ImageMetadata(encoded) [{}]>", self.0.replace("\n", "\\n"))
        })
    }

    fn debug_image_metadata(&self) -> Option<String> {
        base64::engine::general_purpose::STANDARD
            .decode(&self.0)
            .ok()
            .and_then(|bytes| serde_json::from_slice(bytes.as_slice()).ok())
            .map(|metadata: ImageMetadata| format!("<ImageMetadata(decoded) [{metadata:?}]>"))
    }
}

impl Debug for EncodedKitMetadata {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.try_debug_image_metadata())
    }
}

#[derive(Debug)]
pub struct ImageResolver {
    image: ProjectImage,
    skip_metadata_retrieval: bool,
}

impl ImageResolver {
    pub(crate) fn from_image(image: &ProjectImage) -> Result<Self> {
        Ok(Self {
            image: image.clone(),
            skip_metadata_retrieval: false,
        })
    }

    /// Skip metadata retrieval when resolving images.
    ///
    /// This is useful for SDKs, which don't store image metadata (no deps.)
    pub(crate) fn skip_metadata_retrieval(mut self) -> Self {
        self.skip_metadata_retrieval = true;
        self
    }

    #[instrument(
        level = "trace",
        fields(image = %self.image, uri = %self.image.project_image_uri())
    )]
    /// Calculate the digest of the locked image
    async fn calculate_digest(&self, image_tool: &ImageTool) -> Result<String> {
        let image_uri = self.image.project_image_uri();
        let image_uri_str = image_uri.to_string();
        let manifest_bytes = image_tool.get_manifest(image_uri_str.as_str()).await?;
        let digest = sha2::Sha256::digest(manifest_bytes.as_slice());
        let digest = base64::engine::general_purpose::STANDARD.encode(digest);
        debug!(
            "Calculated digest for locked image '{}': '{}'",
            image_uri, digest,
        );
        Ok(digest)
    }

    #[instrument(
        level = "trace",
        fields(image = %self.image, uri = %self.image.project_image_uri())
    )]
    async fn get_manifest(&self, image_tool: &ImageTool) -> Result<ManifestListView> {
        let uri = self.image.project_image_uri().to_string();
        debug!(image=%self.image, uri, "Fetching image manifest.");
        let manifest_bytes = image_tool.get_manifest(uri.as_str()).await?;
        serde_json::from_slice(manifest_bytes.as_slice())
            .context("failed to deserialize manifest list")
    }

    #[instrument(
        level = "trace",
        fields(image = %self.image, uri = %self.image.project_image_uri())
    )]
    pub(crate) async fn resolve(
        &self,
        image_tool: &ImageTool,
    ) -> Result<(LockedImage, Option<ImageMetadata>)> {
        // First get the manifest list
        let uri = self.image.project_image_uri();
        info!("Resolving dependency image dependency '{}'.", self.image);

        let manifest_list = self.get_manifest(image_tool).await?;
        let runtimes = manifest_list
            .runtime_manifests()
            .with_context(|| format!("invalid runtime manifests at {uri}"))?;
        let registry = uri
            .registry
            .as_ref()
            .context("no registry found for image")?;

        let locked_image = LockedImage {
            name: self.image.name().to_owned(),
            version: self.image.version().to_owned(),
            vendor: self.image.vendor_name().to_owned(),
            // The source is the image uri without the tag, which is the digest
            source: self.image.original_source_uri().to_string(),
            digest: self.calculate_digest(image_tool).await?,
        };

        if self.skip_metadata_retrieval {
            return Ok((locked_image, None));
        }

        debug!("Extracting kit metadata from OCI image");
        let embedded_kit_metadata = stream::iter(runtimes).then(|runtime| {
            let registry = registry.clone();
            let repo = uri.repo.clone();
            async move {
                let image_uri = format!("{registry}/{repo}@{}", runtime.manifest.digest);
                EncodedKitMetadata::try_from_image(&image_uri, image_tool).await
            }
        });
        pin_mut!(embedded_kit_metadata);

        let canonical_metadata = embedded_kit_metadata
            .try_next()
            .await?
            .context(format!("could not find metadata for kit {uri}"))?;

        trace!("Checking that all manifests refer to the same kit.");
        while let Some(kit_metadata) = embedded_kit_metadata.try_next().await? {
            if kit_metadata != canonical_metadata {
                error!(
                    ?canonical_metadata,
                    ?kit_metadata,
                    "Mismatched kit metadata in manifest list"
                );
                bail!("Metadata does not match between images in manifest list");
            }
        }
        let metadata = canonical_metadata
            .try_into()
            .context("Failed to decode and parse kit metadata")?;

        Ok((locked_image, Some(metadata)))
    }

    #[instrument(
        level = "trace",
        fields(uri = %self.image.project_image_uri(), path = %path.as_ref().display())
    )]
    pub(crate) async fn extract<P>(&self, image_tool: &ImageTool, path: P, arch: &str) -> Result<()>
    where
        P: AsRef<Path>,
    {
        info!(
            "Extracting kit '{}' to '{}'",
            self.image.name(),
            path.as_ref().display()
        );
        let target_path = path.as_ref().join(format!(
            "{}/{}/{arch}",
            self.image.vendor_name(),
            self.image.name()
        ));
        let cache_path = path.as_ref().join("cache");
        create_dir_all(&target_path).await?;
        create_dir_all(&cache_path).await?;

        // First get the manifest for the specific requested architecture
        let uri = self.image.project_image_uri();
        let manifest_list = self.get_manifest(image_tool).await?;
        let docker_arch = DockerArchitecture::try_from(arch)?;
        let manifest = manifest_list
            .runtime_for(docker_arch)
            .with_context(|| format!("failed to select runtime image at {uri}"))?;

        let registry = uri.registry.context("failed to resolve image registry")?;
        let oci_archive = OCIArchive::new(
            registry.as_str(),
            uri.repo.as_str(),
            manifest.digest.as_str(),
            &cache_path,
        )?;

        // Checks for the saved image locally, or else pulls and saves it
        oci_archive.pull_image(image_tool).await?;

        // Checks if this archive has already been extracted by checking a digest file
        // otherwise cleans up the path and unpacks the archive
        oci_archive.unpack_layers(&target_path).await?;

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::project::{ArtifactVendor, Vendor};
    use async_trait::async_trait;
    use oci_cli_wrapper::ImageToolImpl;
    use serde_json::{json, Value};
    use std::collections::{BTreeMap, HashMap};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use test_case::test_case;

    #[test]
    fn test_try_debug_image_metadata_succeeds() {
        // Given a valid encoded metadata string,
        // When we attempt to decode it for debugging,
        // Then the debug string is marked as having been decoded.
        let encoded = EncodedKitMetadata(
            "eyJraXQiOltdLCJuYW1lIjoiYm90dGxlcm9ja2V0LWNvcmUta2l0Iiwic2RrIjp7ImRpZ2VzdCI6ImlyY09EUl\
            d3ZmxjTTdzaisrMmszSk5RWkovb3ZDUVRpUlkrRFpvaGdrNlk9IiwibmFtZSI6InRoYXItYmUtYmV0YS1zZGsiL\
            CJzb3VyY2UiOiJwdWJsaWMuZWNyLmF3cy91MWczYzh6NC90aGFyLWJlLWJldGEtc2RrOnYwLjQzLjAiLCJ2ZW5k\
            b3IiOiJib3R0bGVyb2NrZXQtbmV3IiwidmVyc2lvbiI6IjAuNDMuMCJ9LCJ2ZXJzaW9uIjoiMi4wLjAifQo="
                .to_string()
        );
        assert!(encoded.debug_image_metadata().is_some());
    }

    #[test]
    fn test_try_debug_image_metadata_fails() {
        // Given an invalid encoded metadata string,
        // When we attempt to decode it for debugging,
        // Then the debug string is marked as remaining encoded.
        let junk_data = EncodedKitMetadata("abcdefghijklmnophello".to_string());
        assert!(junk_data.debug_image_metadata().is_none());
    }

    #[test]
    fn test_extract_encoded_kit_metadata_fails_no_label() {
        EncodedKitMetadata::extract_encoded_kit_metadata(&ConfigView {
            labels: HashMap::from([("foo".to_string(), "bar".to_string())]),
        })
        .expect_err("no label");
    }

    #[test]
    fn test_extract_encoded_kit_metadata_fails_older_metadata() {
        let err = EncodedKitMetadata::extract_encoded_kit_metadata(&ConfigView {
            labels: HashMap::from([(format!("{KIT_METADATA_LABEL_PREFIX}v0"), "bar".to_string())]),
        })
        .expect_err("too old")
        .to_string();

        assert!(err.contains("older") && err.contains("incompatibilities"));
    }

    #[test]
    fn test_extract_encoded_kit_metadata_fails_newer_metadata() {
        let err = EncodedKitMetadata::extract_encoded_kit_metadata(&ConfigView {
            labels: HashMap::from([(
                format!("{KIT_METADATA_LABEL_PREFIX}v9999"),
                "bar".to_string(),
            )]),
        })
        .expect_err("too new")
        .to_string();

        assert!(err.contains("newer") && err.contains("incompatibilities"));
    }

    #[test]
    fn test_extract_encoded_kit_metadata_fails_metadata_ver_unparseable() {
        let err = EncodedKitMetadata::extract_encoded_kit_metadata(&ConfigView {
            labels: HashMap::from([(
                format!("{KIT_METADATA_LABEL_PREFIX}notaversion"),
                "foo".to_string(),
            )]),
        })
        .expect_err("not a version")
        .to_string();

        assert!(err.contains("different") && err.contains("incompatibilities"));
    }

    #[test]
    fn test_extract_encoded_kit_metadata_succeeds_current_metadata_version() {
        assert_eq!(
            EncodedKitMetadata::extract_encoded_kit_metadata(&ConfigView {
                labels: HashMap::from([(
                    format!("{KIT_METADATA_LABEL_PREFIX}{SUPPORTED_KIT_METADATA_VERSION}"),
                    "bar".to_string(),
                )]),
            })
            .unwrap(),
            "bar".to_string()
        );
    }

    #[derive(Debug, Default, PartialEq, Eq)]
    struct Requests {
        configs: Vec<String>,
        pulls: Vec<String>,
    }

    #[derive(Debug)]
    struct RecordingImageTool {
        manifest: Vec<u8>,
        configs: HashMap<String, String>,
        archive: BTreeMap<PathBuf, Vec<u8>>,
        requests: Arc<Mutex<Requests>>,
    }

    #[async_trait]
    impl ImageToolImpl for RecordingImageTool {
        async fn get_manifest(&self, _uri: &str) -> oci_cli_wrapper::Result<Vec<u8>> {
            Ok(self.manifest.clone())
        }

        async fn get_config(&self, uri: &str) -> oci_cli_wrapper::Result<ConfigView> {
            self.requests.lock().unwrap().configs.push(uri.to_owned());
            let encoded = self.configs.get(uri).expect("unexpected config request");
            Ok(ConfigView {
                labels: HashMap::from([(supported_kit_metadata_label(), encoded.clone())]),
            })
        }

        async fn pull_oci_image(&self, path: &Path, uri: &str) -> oci_cli_wrapper::Result<()> {
            self.requests.lock().unwrap().pulls.push(uri.to_owned());
            assert!(!self.archive.is_empty(), "unexpected image pull");
            for (relative_path, contents) in &self.archive {
                let path = path.join(relative_path);
                tokio::fs::create_dir_all(path.parent().unwrap())
                    .await
                    .map_err(|source| oci_cli_wrapper::error::Error::ArchiveExtract { source })?;
                tokio::fs::write(path, contents)
                    .await
                    .map_err(|source| oci_cli_wrapper::error::Error::ArchiveExtract { source })?;
            }
            Ok(())
        }

        async fn push_oci_archive(&self, _path: &Path, _uri: &str) -> oci_cli_wrapper::Result<()> {
            panic!("unexpected archive push");
        }

        async fn push_multi_platform_manifest(
            &self,
            _platform_images: Vec<(DockerArchitecture, String)>,
            _uri: &str,
        ) -> oci_cli_wrapper::Result<()> {
            panic!("unexpected manifest push");
        }
    }

    fn image_tool(
        manifests: Vec<Value>,
        configs: HashMap<String, String>,
        archive: BTreeMap<PathBuf, Vec<u8>>,
    ) -> (ImageTool, Arc<Mutex<Requests>>) {
        let requests = Arc::new(Mutex::new(Requests::default()));
        let tool = RecordingImageTool {
            manifest: serde_json::to_vec(&json!({
                "schemaVersion": 2,
                "mediaType": "application/vnd.oci.image.index.v1+json",
                "manifests": manifests
            }))
            .unwrap(),
            configs,
            archive,
            requests: Arc::clone(&requests),
        };
        (ImageTool::new(Box::new(tool)), requests)
    }

    fn resolver() -> ImageResolver {
        let vendor = ValidIdentifier("test-vendor".to_owned());
        ImageResolver::from_image(&ProjectImage {
            image: Image {
                name: ValidIdentifier("test-kit".to_owned()),
                version: Version::new(1, 0, 0),
                vendor: vendor.clone(),
            },
            vendor: ArtifactVendor::verbatim(
                vendor,
                Vendor {
                    registry: "registry.example.test".to_owned(),
                },
            ),
        })
        .unwrap()
    }

    fn image_uri(digest: &str) -> String {
        format!("registry.example.test/test-kit@{digest}")
    }

    fn runtime_descriptor(architecture: &str, digest: &str) -> Value {
        json!({
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "size": 671,
            "digest": digest,
            "platform": {"architecture": architecture, "os": "linux"}
        })
    }

    fn attestation_descriptor() -> Value {
        let index: Value =
            serde_json::from_str(include_str!("fixtures/attestation-index.json")).unwrap();
        index["manifests"][1].clone()
    }

    fn encoded_metadata(version: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(
            serde_json::to_vec(&json!({
                "name": "test-kit",
                "version": version,
                "sdk": {"name": "test-sdk", "vendor": "test-vendor", "version": "1.0.0"},
                "kit": []
            }))
            .unwrap(),
        )
    }

    #[test_case(false; "runtime first")]
    #[test_case(true; "attestation first")]
    #[tokio::test]
    async fn resolve_reads_only_runtime_configs(reverse: bool) {
        let mut manifests = vec![
            runtime_descriptor("amd64", "sha256:amd"),
            attestation_descriptor(),
            runtime_descriptor("arm64", "sha256:arm"),
        ];
        if reverse {
            manifests.reverse();
        }
        let expected_configs = if reverse {
            vec![image_uri("sha256:arm"), image_uri("sha256:amd")]
        } else {
            vec![image_uri("sha256:amd"), image_uri("sha256:arm")]
        };
        let configs = expected_configs
            .iter()
            .map(|uri| (uri.clone(), encoded_metadata("1.0.0")))
            .collect();
        let (tool, requests) = image_tool(manifests, configs, BTreeMap::new());
        let (locked, metadata) = resolver().resolve(&tool).await.unwrap();
        let metadata = metadata.unwrap();
        assert_eq!(locked.name.as_ref(), "test-kit");
        assert_eq!(metadata.sdk.name.as_ref(), "test-sdk");
        assert!(metadata.kits.is_empty());
        assert_eq!(
            *requests.lock().unwrap(),
            Requests {
                configs: expected_configs,
                pulls: vec![],
            }
        );
    }

    #[tokio::test]
    async fn resolve_rejects_mismatched_runtime_metadata() {
        let manifests = vec![
            runtime_descriptor("amd64", "sha256:amd"),
            attestation_descriptor(),
            runtime_descriptor("arm64", "sha256:arm"),
        ];
        let configs = HashMap::from([
            (image_uri("sha256:amd"), encoded_metadata("1.0.0")),
            (image_uri("sha256:arm"), encoded_metadata("2.0.0")),
        ]);
        let (tool, requests) = image_tool(manifests, configs, BTreeMap::new());
        let error = resolver().resolve(&tool).await.unwrap_err();
        assert!(error
            .to_string()
            .contains("Metadata does not match between images"));
        assert_eq!(
            *requests.lock().unwrap(),
            Requests {
                configs: vec![image_uri("sha256:amd"), image_uri("sha256:arm")],
                pulls: vec![],
            }
        );
    }

    #[tokio::test]
    async fn sdk_resolution_skips_configs_after_runtime_validation() {
        let index: Value =
            serde_json::from_str(include_str!("fixtures/attestation-index.json")).unwrap();
        let (tool, requests) = image_tool(
            index["manifests"].as_array().unwrap().clone(),
            HashMap::new(),
            BTreeMap::new(),
        );
        let (_, metadata) = resolver()
            .skip_metadata_retrieval()
            .resolve(&tool)
            .await
            .unwrap();
        assert!(metadata.is_none());
        assert_eq!(*requests.lock().unwrap(), Requests::default());
    }

    #[test_case(false; "kit")]
    #[test_case(true; "sdk")]
    #[tokio::test]
    async fn resolve_validates_all_descriptors_before_reading_configs(skip_metadata: bool) {
        let cases = [
            vec![attestation_descriptor()],
            vec![
                runtime_descriptor("amd64", "sha256:valid"),
                runtime_descriptor("unknown", "sha256:invalid"),
            ],
            vec![
                runtime_descriptor("amd64", "sha256:first"),
                runtime_descriptor("amd64", "sha256:second"),
            ],
        ];
        for manifests in cases {
            let (tool, requests) = image_tool(manifests, HashMap::new(), BTreeMap::new());
            let mut resolver = resolver();
            if skip_metadata {
                resolver = resolver.skip_metadata_retrieval();
            }
            assert!(resolver.resolve(&tool).await.is_err());
            assert_eq!(*requests.lock().unwrap(), Requests::default());
        }
    }

    fn archive_fixture() -> (Value, BTreeMap<PathBuf, Vec<u8>>) {
        let payload = b"selected runtime artifact\n";
        let mut layer = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len().try_into().unwrap());
        header.set_mode(0o644);
        header.set_cksum();
        layer
            .append_data(&mut header, "artifacts/runtime.txt", payload.as_slice())
            .unwrap();
        let layer = layer.into_inner().unwrap();
        let layer_digest = format!("sha256:{:x}", sha2::Sha256::digest(&layer));
        let config = b"{}";
        let config_digest = format!("sha256:{:x}", sha2::Sha256::digest(config));
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config.len()
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar",
                "digest": layer_digest,
                "size": layer.len()
            }]
        }))
        .unwrap();
        let digest = format!("sha256:{:x}", sha2::Sha256::digest(&manifest));
        let descriptor = json!({
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": digest,
            "size": manifest.len()
        });
        let archive = BTreeMap::from([
            (
                PathBuf::from("index.json"),
                serde_json::to_vec(&json!({
                    "schemaVersion": 2,
                    "manifests": [
                        runtime_descriptor("amd64", "sha256:unrelated"),
                        descriptor
                    ]
                }))
                .unwrap(),
            ),
            (
                PathBuf::from(format!("blobs/{}", digest.replace(':', "/"))),
                manifest,
            ),
            (
                PathBuf::from(format!("blobs/{}", config_digest.replace(':', "/"))),
                config.to_vec(),
            ),
            (
                PathBuf::from(format!("blobs/{}", layer_digest.replace(':', "/"))),
                layer,
            ),
        ]);
        (descriptor, archive)
    }

    #[test_case("x86_64", "amd64", false; "amd64 runtime first")]
    #[test_case("x86_64", "amd64", true; "amd64 attestation first")]
    #[test_case("aarch64", "arm64", false; "arm64 runtime first")]
    #[test_case("aarch64", "arm64", true; "arm64 attestation first")]
    #[tokio::test]
    async fn extract_pulls_selected_digest_and_unpacks_its_platformless_archive(
        requested: &str,
        architecture: &str,
        reverse: bool,
    ) {
        let (mut runtime, archive) = archive_fixture();
        let digest = runtime["digest"].as_str().unwrap().to_owned();
        runtime["platform"] = json!({"architecture": architecture, "os": "linux"});
        let other_architecture = if architecture == "amd64" {
            "arm64"
        } else {
            "amd64"
        };
        let mut manifests = vec![
            runtime,
            attestation_descriptor(),
            runtime_descriptor(other_architecture, "sha256:other"),
        ];
        if reverse {
            manifests.reverse();
        }
        let (tool, requests) = image_tool(manifests, HashMap::new(), archive);
        let output = tempfile::tempdir().unwrap();
        resolver()
            .extract(&tool, output.path(), requested)
            .await
            .unwrap();
        let target = output.path().join("test-vendor/test-kit").join(requested);
        assert_eq!(
            tokio::fs::read(target.join("artifacts/runtime.txt"))
                .await
                .unwrap(),
            b"selected runtime artifact\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(target.join("digest"))
                .await
                .unwrap(),
            digest
        );
        assert_eq!(
            *requests.lock().unwrap(),
            Requests {
                configs: vec![],
                pulls: vec![image_uri(&digest)],
            }
        );
    }

    #[test_case(0; "requested digest missing")]
    #[test_case(2; "requested digest duplicated")]
    #[tokio::test]
    async fn extract_rejects_archive_without_unique_requested_digest(copies: usize) {
        let (mut runtime, mut archive) = archive_fixture();
        let digest = runtime["digest"].as_str().unwrap().to_owned();
        archive.insert(
            PathBuf::from("index.json"),
            serde_json::to_vec(&json!({
                "schemaVersion": 2,
                "manifests": vec![runtime.clone(); copies]
            }))
            .unwrap(),
        );
        runtime["platform"] = json!({"architecture": "amd64", "os": "linux"});
        let (tool, requests) = image_tool(vec![runtime], HashMap::new(), archive);
        let output = tempfile::tempdir().unwrap();
        assert!(resolver()
            .extract(&tool, output.path(), "x86_64")
            .await
            .is_err());
        assert!(!output
            .path()
            .join("test-vendor/test-kit/x86_64/artifacts/runtime.txt")
            .exists());
        assert_eq!(
            *requests.lock().unwrap(),
            Requests {
                configs: vec![],
                pulls: vec![image_uri(&digest)],
            }
        );
    }

    #[tokio::test]
    async fn extract_rejects_ambiguous_runtime_before_pulling() {
        let (tool, requests) = image_tool(
            vec![
                runtime_descriptor("amd64", "sha256:first"),
                runtime_descriptor("amd64", "sha256:second"),
            ],
            HashMap::new(),
            BTreeMap::new(),
        );
        let output = tempfile::tempdir().unwrap();
        assert!(resolver()
            .extract(&tool, output.path(), "x86_64")
            .await
            .is_err());
        assert_eq!(*requests.lock().unwrap(), Requests::default());
    }
}
