/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::borrow::Cow;
use std::sync::Arc;

use allocative::Allocative;
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use buck2_artifact::artifact::build_artifact::BuildArtifact;
use buck2_build_api::actions::Action;
use buck2_build_api::actions::ActionExecutionCtx;
use buck2_build_api::actions::UnregisteredAction;
use buck2_build_api::actions::errors::execute_error::ExecuteError;
use buck2_build_api::actions::execute::action_executor::ActionExecutionKind;
use buck2_build_api::actions::execute::action_executor::ActionExecutionMetadata;
use buck2_build_api::actions::execute::action_executor::ActionOutputs;
use buck2_build_api::artifact_groups::ArtifactGroup;
use buck2_build_signals::env::WaitingData;
use buck2_common::cas_digest::CasDigestConfig;
use buck2_common::cas_digest::RawDigest;
use buck2_common::file_ops::metadata::FileDigest;
use buck2_common::file_ops::metadata::FileMetadata;
use buck2_common::file_ops::metadata::TrackedFileDigest;
use buck2_common::io::trace::TracingIoProvider;
use buck2_core::category::CategoryRef;
use buck2_core::fs::buck_out_path::BuildArtifactPath;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_error::BuckErrorContext;
use buck2_error::ErrorTag;
use buck2_error::buck2_error;
use buck2_error::conversion::from_any_with_tag;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::digest::CasDigestToReExt;
use buck2_execute::digest_config::DigestConfig;
use buck2_execute::execute::clean_output_paths::CleanOutputPaths;
use buck2_execute::execute::command_executor::ActionExecutionTimingData;
use buck2_execute::materialize::http::Checksum;
use buck2_execute::materialize::http::http_download;
use buck2_execute::materialize::http::http_head;
use buck2_execute::materialize::materializer::CasDownloadInfo;
use buck2_execute::materialize::materializer::DeclareArtifactPayload;
use buck2_execute::materialize::materializer::DeclareMatchOutcome;
use buck2_execute::re::presence::NegativeCache;
use buck2_hash::BuckMutInsertionSet;
use buck2_http::HttpClient;
use dupe::Dupe;
use mini_vec::MiniBoxSlice;
use pagable::Pagable;
use pagable::pagable_typetag;
use remote_execution::NamedDigest;
use starlark::values::OwnedFrozen;
use starlark::values::Value;

use crate::actions::impls::offline;

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Input)]
enum DownloadFileActionError {
    #[error("Exactly one output file must be specified for a download file action, got {0}")]
    WrongNumberOfOutputs(usize),
    #[error(
        "Downloads using content-based path {0} must supply metadata (usually in the form of a sha1)!"
    )]
    ContentBasedPathWithoutMetadata(BuildArtifactPath),
}

enum DeclaredMetadata {
    /// The file's digest is known without downloading it.
    Known(FileMetadata),
    /// No checksum the digest config accepts, or no size: only a download can tell.
    Unknown,
    /// The size had to come from a HEAD request, and that failed.
    HeadFailed(buck2_error::Error),
}

#[derive(Debug, Allocative, Pagable)]
pub(crate) struct UnregisteredDownloadFileAction {
    checksum: Checksum,
    size_bytes: Option<u64>,
    url: Arc<str>,
    vpnless_url: Option<Arc<str>>,
    is_executable: bool,
}

impl UnregisteredDownloadFileAction {
    pub(crate) fn new(
        checksum: Checksum,
        size_bytes: Option<u64>,
        url: Arc<str>,
        vpnless_url: Option<Arc<str>>,
        is_executable: bool,
    ) -> Self {
        Self {
            checksum,
            size_bytes,
            url,
            vpnless_url,
            is_executable,
        }
    }
}

impl UnregisteredAction for UnregisteredDownloadFileAction {
    fn register(
        self: Box<Self>,
        outputs: BuckMutInsertionSet<BuildArtifact>,
        _starlark_data: Option<OwnedFrozen<Value<'static>>>,
        _error_handler: Option<OwnedFrozen<Value<'static>>>,
    ) -> buck2_error::Result<Box<dyn Action>> {
        Ok(Box::new(DownloadFileAction::new(outputs, *self)?))
    }
}

#[derive(Debug, Allocative, Pagable)]
struct DownloadFileAction {
    outputs: MiniBoxSlice<BuildArtifact>,
    inner: UnregisteredDownloadFileAction,
}

impl DownloadFileAction {
    fn new(
        outputs: BuckMutInsertionSet<BuildArtifact>,
        inner: UnregisteredDownloadFileAction,
    ) -> buck2_error::Result<Self> {
        if outputs.len() != 1 {
            Err(DownloadFileActionError::WrongNumberOfOutputs(outputs.len()).into())
        } else {
            Ok(Self {
                outputs: outputs.into_iter().collect(),
                inner,
            })
        }
    }

    fn output(&self) -> &BuildArtifact {
        self.outputs
            .iter()
            .next()
            .expect("a single artifact by construction")
    }

    fn url(&self, client: &HttpClient) -> &Arc<str> {
        if client.supports_vpnless() {
            self.inner.vpnless_url.as_ref().unwrap_or(&self.inner.url)
        } else {
            &self.inner.url
        }
    }

    /// The declared checksum that serves as the CAS digest of the file: the SHA1 checksum when
    /// the CAS allows SHA1, or else the SHA256 checksum when the CAS allows SHA256.
    fn declared_digest(&self, digest_config: DigestConfig) -> Option<RawDigest> {
        if digest_config.cas_digest_config().allows_sha1() {
            self.inner
                .checksum
                .sha1()
                .and_then(|sha1| RawDigest::parse_sha1(sha1.as_bytes()).ok())
        } else if digest_config.cas_digest_config().allows_sha256() {
            self.inner
                .checksum
                .sha256()
                .and_then(|sha256| RawDigest::parse_sha256(sha256.as_bytes()).ok())
        } else {
            None
        }
    }

    /// Works out what the downloaded file's metadata will be without downloading it.
    async fn declared_metadata(
        &self,
        client: &HttpClient,
        digest_config: DigestConfig,
    ) -> DeclaredMetadata {
        let digest = match self.declared_digest(digest_config) {
            Some(digest) => digest,
            None => return DeclaredMetadata::Unknown,
        };

        let size = match self.inner.size_bytes {
            Some(s) => Some(s),
            None => match self.head_content_length(client).await {
                Ok(size) => size,
                Err(e) => return DeclaredMetadata::HeadFailed(e),
            },
        };

        match size {
            Some(size) => {
                let digest = TrackedFileDigest::new(
                    FileDigest::new(digest, size),
                    digest_config.cas_digest_config(),
                );
                DeclaredMetadata::Known(FileMetadata {
                    digest,
                    is_executable: self.inner.is_executable,
                })
            }
            None => DeclaredMetadata::Unknown,
        }
    }

    /// The `Content-Length` a HEAD request reports for the URL, if the server sends one.
    async fn head_content_length(&self, client: &HttpClient) -> buck2_error::Result<Option<u64>> {
        let url = self.url(client);
        let head = http_head(client, url)
            .await
            .map_err(|e| e.tag([ErrorTag::DownloadFileHeadRequest]))?;

        head.headers()
            .get(http::header::CONTENT_LENGTH)
            .map(|content_length| {
                let content_length = content_length
                    .to_str()
                    .map_err(|e| from_any_with_tag(e, buck2_error::ErrorTag::Http))
                    .buck_error_context("Header is not valid utf-8")?;
                let content_length_number =
                    content_length.parse().with_buck_error_context(|| {
                        format!("Header is not a number: `{content_length}`")
                    })?;
                buck2_error::Ok(content_length_number)
            })
            .transpose()
            .with_buck_error_context(|| {
                format!(
                    "Request to `{}` returned an invalid `{}` header",
                    url,
                    http::header::CONTENT_LENGTH
                )
            })
    }

    fn output_path(
        &self,
        ctx: &dyn ActionExecutionCtx,
        value: &ArtifactValue,
    ) -> buck2_error::Result<ProjectRelativePathBuf> {
        let path = self.output().get_path();
        ctx.fs().resolve_build(
            path,
            path.is_content_based_path()
                .then(|| value.content_based_path_hash())
                .as_ref(),
        )
    }

    /// Declares the output as a CAS download when the Remote Asset API knows the content of the
    /// declared checksum that serves as the CAS digest, at `size` when that is known, and the CAS
    /// holds the content. A server may put content into the CAS that it fetched elsewhere, so this
    /// can succeed after `declare_from_cas` found the content missing. Without a `size`, it also
    /// spares the HEAD request for the size. `None` in every other case, including when the server
    /// can't answer.
    async fn declare_from_asset_api(
        &self,
        ctx: &dyn ActionExecutionCtx,
        size: Option<u64>,
    ) -> buck2_error::Result<Option<ArtifactValue>> {
        if !ctx.cas_configured() {
            return Ok(None);
        }
        let client = ctx.re_client().with_use_case(ctx.invocation_re_use_case());
        if !client.has_remote_asset_api()? {
            return Ok(None);
        }
        // Without a checksum that serves as the CAS digest, nothing can check the content that
        // the server associates with the download, because a server may store a push without
        // checking its qualifiers.
        let Some(declared) = self.declared_digest(ctx.digest_config()) else {
            return Ok(None);
        };

        let (uris, qualifiers) = self.remote_asset(ctx.digest_config());
        let found = match client
            .fetch_blob(uris, qualifiers, declared.algorithm())
            .await
        {
            Ok(Some(found)) => found,
            Ok(None) => return Ok(None),
            Err(e) => {
                // Falling back to the URL is correct, but a server that can't answer would
                // silently turn every lookup into a request to the URL, which should be visible
                // somewhere.
                buck2_core::soft_error!(
                    "download_file_asset_fetch_failed",
                    e.context(format!(
                        "Remote Asset lookup for `{}` failed; asking the URL instead",
                        self.inner.url
                    ))
                );
                return Ok(None);
            }
        };
        // Content of another digest isn't the content of this download. `declare_from_cas` asks the
        // CAS for the blob at the size the server gave, as it does for a size from `size_bytes` or
        // from the HEAD request.
        if found.hash != declared.to_string()
            || found.size_in_bytes < 0
            || size.is_some_and(|size| size != found.size_in_bytes as u64)
        {
            return Ok(None);
        }

        let metadata = FileMetadata {
            digest: TrackedFileDigest::new(
                FileDigest::new(declared, found.size_in_bytes as u64),
                ctx.digest_config().cas_digest_config(),
            ),
            is_executable: self.inner.is_executable,
        };
        // The server just reported the content in the CAS, so a miss from the negative cache would
        // be stale.
        self.declare_from_cas(ctx, &metadata, NegativeCache::Bypassed)
            .await
    }

    /// Declares the output as a CAS download when the CAS already holds the content, which
    /// leaves nothing to fetch from the origin server or to write to disk now. `None` when the
    /// content is not there, is about to expire, or there is no CAS to ask. Asked under
    /// `--local-only` and `--no-remote-cache` too, unlike a write's or copy's probe
    /// (`ActionExecutionCtx::may_probe_cas`): the CAS stands in for the URL here, not for a cache.
    async fn declare_from_cas(
        &self,
        ctx: &dyn ActionExecutionCtx,
        metadata: &FileMetadata,
        negative_cache: NegativeCache,
    ) -> buck2_error::Result<Option<ArtifactValue>> {
        if !ctx.cas_configured() {
            return Ok(None);
        }
        let use_case = ctx.invocation_re_use_case();
        let info = Arc::new(CasDownloadInfo::new_probed(use_case));
        let digest = metadata.digest.data();

        // The CAS reports every digest of size 0 as present, so the probe cannot tell a checksum
        // declared with a size of 0 apart from the empty file. Only the download can.
        if digest.size() == 0
            && !ctx
                .digest_config()
                .cas_digest_config()
                .is_empty_digest(digest)
        {
            return Ok(None);
        }

        let expiration = match ctx
            .re_client()
            .with_use_case(use_case)
            .check_presence(vec![metadata.digest.dupe()], negative_cache, &info)
            .await
        {
            Ok(presence) => match presence.into_iter().next().flatten() {
                Some(expiration) => expiration,
                None => return Ok(None),
            },
            Err(e) => {
                // Falling back to the download is correct for this action, but a CAS that cannot
                // answer this query would silently turn every download into an origin fetch,
                // which should be visible somewhere.
                buck2_core::soft_error!(
                    "download_file_cas_probe_failed",
                    e.context(format!(
                        "CAS lookup for `{digest}` failed; downloading instead"
                    ))
                );
                return Ok(None);
            }
        };

        let value = ArtifactValue::file(FileMetadata {
            digest: TrackedFileDigest::new_expires(
                digest.dupe(),
                expiration,
                ctx.digest_config().cas_digest_config(),
            ),
            is_executable: metadata.is_executable,
        });
        let path = self.output_path(ctx, &value)?;
        ctx.materializer()
            .declare_cas_many(
                info,
                vec![DeclareArtifactPayload {
                    path,
                    artifact: value.dupe(),
                }],
            )
            .await?;

        Ok(Some(value))
    }

    /// Declares the output as the file at the output path when the materializer already has
    /// exactly this content there from an earlier daemon. `None` otherwise.
    async fn declare_from_disk(
        &self,
        ctx: &dyn ActionExecutionCtx,
        metadata: &FileMetadata,
    ) -> buck2_error::Result<Option<ArtifactValue>> {
        let materializer = ctx.materializer();
        let value = ArtifactValue::file(metadata.dupe());
        let path = self.output_path(ctx, &value)?;
        let DeclareMatchOutcome::Match = materializer
            .declare_match(vec![(path.clone(), value.dupe())])
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(value))
    }

    /// Puts the content at the output path now.
    async fn download(
        &self,
        ctx: &dyn ActionExecutionCtx,
        client: &HttpClient,
        url: &str,
        metadata: Option<&FileMetadata>,
    ) -> buck2_error::Result<(ArtifactValue, ActionExecutionKind)> {
        let materializer = ctx.materializer();

        let path = match metadata {
            Some(metadata) => self.output_path(ctx, &ArtifactValue::file(metadata.dupe()))?,
            None => ctx.fs().resolve_build(self.output().get_path(), None)?,
        };

        // Whatever is at the path is stale or untracked; the `declare_existing` below replaces
        // the materializer's record of it, so the disk has to be cleared to match. The lease is
        // held until that report is in.
        let output_lease = materializer.prepare_outputs(vec![path.clone()]).await?;
        ctx.blocking_executor()
            .execute_io(
                Box::new(CleanOutputPaths {
                    paths: vec![path.clone()],
                }),
                ctx.cancellation_context(),
            )
            .await?;

        let digest = http_download(
            client,
            ctx.fs().fs(),
            ctx.digest_config(),
            &path,
            url,
            &self.inner.checksum,
            self.inner.is_executable,
        )
        .await?;

        // RE knows this file by the digest (checksum, size), where the size came from
        // `size_bytes` or the HEAD response rather than from the content. A wrong size would leave
        // every remote consumer unable to find its input, so it is caught here.
        if let Some(metadata) = metadata
            && digest.size() != metadata.digest.size()
        {
            return Err(buck2_error!(
                ErrorTag::DownloadSizeMismatch,
                "Downloaded size ({}) does not match expected size ({})",
                digest.size(),
                metadata.digest.size(),
            ));
        }

        // The declared metadata, when there is any, is the value: the checksum verified the
        // content and the size was checked above, and a content-based output path was resolved
        // from it. The digest the download computed is under the digest config's preferred
        // algorithm, which need not be the checksum's, so it only stands in when nothing was
        // declared.
        let file = match metadata {
            Some(metadata) => metadata.dupe(),
            None => FileMetadata {
                digest,
                is_executable: self.inner.is_executable,
            },
        };
        let value = ArtifactValue::file(file.dupe());
        materializer
            .declare_existing(
                &output_lease,
                vec![DeclareArtifactPayload {
                    path: path.clone(),
                    artifact: value.dupe(),
                }],
            )
            .await?;

        // Without a declared checksum that serves as the CAS digest, the CAS lookup can't find
        // the file. The upload is then only useful for the push, which needs the file in the CAS.
        if (metadata.is_some() || self.pushes_to_asset_api(ctx)?)
            && self.upload_to_cas(ctx, &path, &file).await?
        {
            self.push_to_asset_api(ctx, &file).await?;
        }

        Ok((value, ActionExecutionKind::Simple))
    }

    /// Lets the probe in `declare_from_cas` find the file on other machines. Returns whether the
    /// CAS holds the file afterwards.
    async fn upload_to_cas(
        &self,
        ctx: &dyn ActionExecutionCtx,
        path: &ProjectRelativePath,
        metadata: &FileMetadata,
    ) -> buck2_error::Result<bool> {
        if !ctx.run_action_knobs().upload_downloads_to_cas || !ctx.cas_configured() {
            return Ok(false);
        }
        let file = NamedDigest {
            name: ctx
                .fs()
                .fs()
                .resolve(path)
                .as_maybe_relativized_str()?
                .to_owned(),
            digest: metadata.digest.to_re(),
            ..Default::default()
        };
        if let Err(e) = ctx
            .re_client()
            .with_use_case(ctx.invocation_re_use_case())
            .upload_files_and_directories(vec![file], vec![], vec![])
            .await
        {
            buck2_core::soft_error!(
                "download_file_cas_upload_failed",
                e.context(format!("CAS upload for `{}` failed", metadata.digest))
            );
            return Ok(false);
        }
        Ok(true)
    }

    /// Whether this download is pushed to the Remote Asset API. A push is a write to the cache,
    /// so it follows the same knob as the upload.
    fn pushes_to_asset_api(&self, ctx: &dyn ActionExecutionCtx) -> buck2_error::Result<bool> {
        Ok(ctx.run_action_knobs().upload_downloads_to_cas
            && ctx.cas_configured()
            && ctx
                .re_client()
                .with_use_case(ctx.invocation_re_use_case())
                .has_remote_asset_api()?)
    }

    /// Lets a server tell the file, which must be in the CAS already, apart from action outputs.
    async fn push_to_asset_api(
        &self,
        ctx: &dyn ActionExecutionCtx,
        metadata: &FileMetadata,
    ) -> buck2_error::Result<()> {
        if !self.pushes_to_asset_api(ctx)? {
            return Ok(());
        }
        let digest = metadata.digest.data();
        let (uris, qualifiers) = self.remote_asset(ctx.digest_config());
        if let Err(e) = ctx
            .re_client()
            .with_use_case(ctx.invocation_re_use_case())
            .push_blob(
                uris,
                qualifiers,
                digest.to_re(),
                digest.raw_digest().algorithm(),
            )
            .await
        {
            buck2_core::soft_error!(
                "download_file_asset_push_failed",
                e.context(format!(
                    "Remote Asset push for `{}` failed",
                    metadata.digest
                ))
            );
        }
        Ok(())
    }

    /// The URLs and qualifiers that the Remote Asset API knows this download by.
    fn remote_asset(&self, digest_config: DigestConfig) -> (Vec<String>, Vec<(String, String)>) {
        let uris = std::iter::once(&self.inner.url)
            .chain(&self.inner.vpnless_url)
            .map(|url| url.to_string())
            .collect();
        let (algorithm, checksum) =
            asset_checksum(&self.inner.checksum, digest_config.cas_digest_config());
        let qualifiers = vec![(
            "checksum.sri".to_owned(),
            subresource_integrity(algorithm, checksum),
        )];
        (uris, qualifiers)
    }

    /// Declares the output from the CAS when it holds the content of the declared checksum, and
    /// downloads it from the URL otherwise.
    async fn declare_or_download(
        &self,
        ctx: &dyn ActionExecutionCtx,
    ) -> Result<(ArtifactValue, ActionExecutionKind), ExecuteError> {
        let client = ctx.http_client();
        let url = self.url(client);
        let is_content_based = self.output().get_path().is_content_based_path();

        let metadata = match self.declared_metadata(client, ctx.digest_config()).await {
            DeclaredMetadata::Known(metadata) => Some(metadata),
            DeclaredMetadata::Unknown => None,
            DeclaredMetadata::HeadFailed(e) => {
                if is_content_based {
                    return Err(e.into());
                }
                // Not a soft error: servers legitimately refuse HEAD, and a server that is
                // actually down fails the GET that follows.
                tracing::debug!(
                    "HEAD request for `{}` failed, downloading instead: {:#}",
                    url,
                    e
                );
                None
            }
        };
        if metadata.is_none() && is_content_based {
            return Err(ExecuteError::Error {
                error: DownloadFileActionError::ContentBasedPathWithoutMetadata(
                    self.output().get_path().dupe(),
                )
                .into(),
            });
        }

        let Some(metadata) = &metadata else {
            return Ok(self.download(ctx, client, url, None).await?);
        };
        // A stale miss only costs the download that would otherwise have been skipped.
        if let Some(value) = self
            .declare_from_cas(ctx, metadata, NegativeCache::Allowed)
            .await?
        {
            self.push_to_asset_api(ctx, metadata).await?;
            return Ok((value, ActionExecutionKind::Deferred));
        }
        // Checked before the Remote Asset API, which can cost the server a transfer of the file.
        if let Some(value) = self.declare_from_disk(ctx, metadata).await? {
            return Ok((value, ActionExecutionKind::Simple));
        }
        // `execute` already asked the Remote Asset API when `size_bytes` is unset.
        if self.inner.size_bytes.is_some()
            && let Some(value) = self
                .declare_from_asset_api(ctx, Some(metadata.digest.size()))
                .await?
        {
            return Ok((value, ActionExecutionKind::Deferred));
        }
        Ok(self.download(ctx, client, url, Some(metadata)).await?)
    }

    /// Execute this action for offline builds (e.g. no network).
    async fn execute_for_offline(
        &self,
        ctx: &mut dyn ActionExecutionCtx,
    ) -> buck2_error::Result<(ActionOutputs, ActionExecutionMetadata)> {
        let outputs = offline::declare_copy_from_offline_cache(ctx, &[self.output()]).await?;

        Ok((
            outputs,
            ActionExecutionMetadata {
                dep_file_db_writes_queued: 0,
                execution_kind: ActionExecutionKind::Simple,
                timing: ActionExecutionTimingData::default(),
                input_files_bytes: None,
                waiting_data: WaitingData::new(),
            },
        ))
    }
}

#[pagable_typetag]
#[async_trait]
impl Action for DownloadFileAction {
    fn kind(&self) -> buck2_data::ActionKind {
        buck2_data::ActionKind::DownloadFile
    }

    fn inputs(&self) -> buck2_error::Result<Cow<'_, [ArtifactGroup]>> {
        Ok(Cow::Borrowed(&[]))
    }

    fn outputs(&self) -> Cow<'_, [BuildArtifact]> {
        Cow::Borrowed(&self.outputs)
    }

    fn first_output(&self) -> &BuildArtifact {
        self.output()
    }

    fn category(&self) -> CategoryRef<'_> {
        CategoryRef::unchecked_new("download_file")
    }

    fn identifier(&self) -> Option<&str> {
        self.outputs
            .iter()
            .next()
            .map(|o| o.get_path().path().as_str())
    }

    async fn execute(
        &self,
        ctx: &mut dyn ActionExecutionCtx,
        waiting_data: WaitingData,
    ) -> Result<(ActionOutputs, ActionExecutionMetadata), ExecuteError> {
        // Early return - if this path exists, it's because we're running in a
        // special offline mode where the HEAD request below will likely fail.
        // Shortcut and just return this path as the action output.
        //
        // This mostly looks like a "copy" action.
        if ctx.run_action_knobs().use_network_action_output_cache {
            return self.execute_for_offline(ctx).await.map_err(Into::into);
        }

        // Without `size_bytes`, the Remote Asset API is asked first, because it can spare the HEAD
        // request for the size.
        let from_asset_api = match self.inner.size_bytes {
            None => self.declare_from_asset_api(ctx, None).await?,
            Some(_) => None,
        };
        let (value, execution_kind) = match from_asset_api {
            Some(value) => (value, ActionExecutionKind::Deferred),
            None => self.declare_or_download(ctx).await?,
        };

        // If we're tracing I/O, get the materializer to copy to the offline cache
        // so we can include it in the offline archive manifest later.
        let io_provider = ctx.io_provider();
        if let Some(tracer) = TracingIoProvider::from_io(io_provider) {
            offline::declare_copy_to_offline_output_cache(ctx, tracer, self.output(), value.dupe())
                .await?;
        }

        Ok((
            ActionOutputs::from_single(self.output().get_path().dupe(), value),
            ActionExecutionMetadata {
                dep_file_db_writes_queued: 0,
                execution_kind,
                timing: ActionExecutionTimingData::default(),
                input_files_bytes: None,
                waiting_data,
            },
        ))
    }
}

/// The checksum that the `checksum.sri` qualifier of a download holds. Qualifier names must be
/// unique in the Remote Asset API, so the qualifier holds one checksum. It is the checksum that
/// serves as the CAS digest (`DownloadFileAction::declared_digest`) when there is one, because
/// every path that pushes the file has checked that checksum: a download checks every declared
/// checksum, but a file from the CAS is known only by its CAS digest. Without such a checksum,
/// only a download pushes the file, and the qualifier holds the strongest declared checksum.
fn asset_checksum(checksum: &Checksum, cas_digest_config: CasDigestConfig) -> (&'static str, &str) {
    match checksum {
        Checksum::Sha1(sha1) | Checksum::Both { sha1, .. } if cas_digest_config.allows_sha1() => {
            ("sha1", sha1)
        }
        Checksum::Sha256(sha256) | Checksum::Both { sha256, .. } => ("sha256", sha256),
        Checksum::Sha1(sha1) => ("sha1", sha1),
    }
}

/// The Subresource Integrity string of a hex `checksum` of `algorithm`.
fn subresource_integrity(algorithm: &str, checksum: &str) -> String {
    // `Checksum::new` accepts only hex digits.
    let bytes = hex::decode(checksum.as_bytes()).expect("a checksum is hex");
    format!("{algorithm}-{}", STANDARD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use buck2_common::cas_digest::testing;
    use buck2_execute::materialize::http::Checksum;

    use super::asset_checksum;
    use super::subresource_integrity;

    const SHA1_OF_FOO: &str = "0beec7b5ea3f0fdbc95d0dd47f3c5bc275da8a33";
    const SHA256_OF_FOO: &str = "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae";

    // TODO: This needs proper tests, but right now it's kind of a pain to get the
    //       action framework up and running to test actions
    #[test]
    fn downloads_file() {}

    #[test]
    fn test_asset_checksum_is_the_cas_digest_or_the_strongest() -> buck2_error::Result<()> {
        // The qualifier holds the checksum that serves as the CAS digest: SHA1 on a CAS that
        // allows SHA1, SHA256 on a SHA256 CAS. On a BLAKE3 CAS no checksum serves as the CAS
        // digest, and the qualifier holds the SHA256 checksum, or the SHA1 checksum when that is
        // the only one. The string is the algorithm and the base64 of the raw checksum.
        let both = Checksum::new(Some(SHA1_OF_FOO), Some(SHA256_OF_FOO))?;
        let only_sha1 = Checksum::new(Some(SHA1_OF_FOO), None)?;
        let sri = |checksum, config| {
            let (algorithm, hex) = asset_checksum(checksum, config);
            subresource_integrity(algorithm, hex)
        };
        let sha1_sri = "sha1-C+7Hteo/D9vJXQ3UfzxbwnXaijM=";
        let sha256_sri = "sha256-LCa0a2j/xo/5m0U8HTBBNBNCLXBkg7+g+YpeiGJm564=";

        assert_eq!(sri(&both, testing::sha1()), sha1_sri);
        assert_eq!(sri(&both, testing::sha256()), sha256_sri);
        assert_eq!(sri(&both, testing::blake3()), sha256_sri);
        assert_eq!(sri(&only_sha1, testing::blake3()), sha1_sri);
        Ok(())
    }
}
