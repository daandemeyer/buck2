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
use std::sync::LazyLock;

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
use buck2_common::cas_digest::RawDigest;
use buck2_common::file_ops::metadata::FileDigest;
use buck2_common::file_ops::metadata::FileMetadata;
use buck2_common::file_ops::metadata::TrackedFileDigest;
use buck2_common::io::trace::TracingIoProvider;
use buck2_core::category::Category;
use buck2_core::content_hash::ContentBasedPathHash;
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
use buck2_execute::materialize::materializer::HeldContent;
use buck2_execute::materialize::materializer::WriteLease;
use buck2_execute::re::presence::NegativeCache;
use buck2_fs::fs_util;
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
}

/// The size a download must have: `size_bytes` when it was given, else the declared metadata's
/// (from the HEAD response). When `size_bytes` was given the metadata's size is `size_bytes`, so
/// one size is checked and a mismatch is reported once.
fn expected_size(metadata: Option<&FileMetadata>, size_bytes: Option<u64>) -> Option<u64> {
    size_bytes.or_else(|| metadata.map(|metadata| metadata.digest.size()))
}

/// Fails if a size was declared (by `size_bytes` or a HEAD response) and the download has another.
fn check_downloaded_size(expected: Option<u64>, actual: u64) -> buck2_error::Result<()> {
    match expected {
        Some(expected) if expected != actual => Err(buck2_error!(
            ErrorTag::DownloadSizeMismatch,
            "Downloaded size ({}) does not match expected size ({})",
            actual,
            expected,
        )),
        _ => Ok(()),
    }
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

    /// The digest of the declared checksum that this action names its output by: the sha1 when
    /// the digest config accepts sha1, else the sha256 when it accepts sha256.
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

    /// Works out what the downloaded file's metadata will be without downloading it: `digest`,
    /// with the size from `size_bytes` or the HEAD response.
    async fn declared_metadata(
        &self,
        client: &HttpClient,
        digest: RawDigest,
        digest_config: DigestConfig,
    ) -> Option<FileMetadata> {
        let size = match self.inner.size_bytes {
            Some(size) => size,
            None => match self.head_content_length(client).await {
                Ok(size) => size?,
                Err(e) => {
                    // Not a soft error: servers legitimately refuse HEAD, and a server that is
                    // actually down fails the GET that follows.
                    tracing::debug!(
                        "HEAD request for `{}` failed, downloading instead: {:#}",
                        self.url(client),
                        e
                    );
                    return None;
                }
            },
        };
        Some(FileMetadata {
            digest: TrackedFileDigest::new(
                FileDigest::new(digest, size),
                digest_config.cas_digest_config(),
            ),
            is_executable: self.inner.is_executable,
        })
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

    /// Where a run action produces this output before it knows the content-based path.
    fn placeholder_path(
        &self,
        ctx: &dyn ActionExecutionCtx,
    ) -> buck2_error::Result<ProjectRelativePathBuf> {
        ctx.fs().resolve_build(
            self.output().get_path(),
            Some(&ContentBasedPathHash::for_output_artifact()),
        )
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

    /// The output's value when the Remote Asset API knows the content of the declared checksum
    /// that serves as the CAS digest, at `size` when that is known, and the CAS holds the content.
    /// A server may put content into the CAS that it fetched elsewhere, so this can succeed after
    /// `value_from_cas` found the content missing. Without a `size`, it also spares the HEAD
    /// request for the size. `None` in every other case, including when the server can't answer.
    async fn value_from_asset_api(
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

        let (uris, qualifiers) = self.remote_asset(&declared);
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
        // Content of another digest isn't the content of this download. `value_from_cas` asks the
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
        self.value_from_cas(ctx, &metadata, NegativeCache::Bypassed)
            .await
    }

    /// The output's value when the CAS already holds the content, which
    /// leaves nothing to fetch from the origin server or to write to disk now. `None` when the
    /// content is not there, is about to expire, there is no CAS to ask, or under
    /// `--no-remote-cache`. Asked under `--local-only` too, unlike a write's or copy's probe
    /// (`ActionExecutionCtx::may_probe_cas`): the CAS stands in for the URL here, not for a cache.
    async fn value_from_cas(
        &self,
        ctx: &dyn ActionExecutionCtx,
        metadata: &FileMetadata,
        negative_cache: NegativeCache,
    ) -> buck2_error::Result<Option<ArtifactValue>> {
        if !ctx.cas_configured() || ctx.skip_cache_read() {
            return Ok(None);
        }
        let use_case = ctx.invocation_re_use_case();
        let info = CasDownloadInfo::new_probed(use_case);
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

        Ok(Some(ArtifactValue::file(FileMetadata {
            digest: TrackedFileDigest::new_expires(
                digest.dupe(),
                expiration,
                ctx.digest_config().cas_digest_config(),
            ),
            is_executable: metadata.is_executable,
        })))
    }

    /// Puts the content at the output path `path` now, which the caller holds `output_lease` for.
    async fn download(
        &self,
        ctx: &dyn ActionExecutionCtx,
        client: &HttpClient,
        url: &str,
        declared: Option<RawDigest>,
        metadata: Option<&FileMetadata>,
        path: ProjectRelativePathBuf,
        output_lease: WriteLease,
    ) -> buck2_error::Result<(ArtifactValue, ActionExecutionKind)> {
        let materializer = ctx.materializer();

        // Whatever is at the path is stale or untracked, and goes before the download writes
        // there. The lease is held until the report of what the download wrote is in.
        // Except for a plain file, which may be another configuration's download of the same
        // content-based path that its consumers are reading: `http_download` replaces it
        // atomically. Nothing at all needs no clearing, and clearing it anyway could remove such a
        // download that lands in between.
        let dest = ctx.fs().fs().resolve(&path);
        let obstructed = match fs_util::symlink_metadata_if_exists(&dest) {
            Ok(metadata) => metadata.is_some_and(|metadata| !metadata.is_file()),
            // Such as a file in a parent position, which clearing repairs.
            Err(_) => true,
        };
        if obstructed {
            ctx.blocking_executor()
                .execute_io(
                    Box::new(CleanOutputPaths {
                        paths: vec![path.clone()],
                    }),
                    ctx.cancellation_context(),
                )
                .await?;
        }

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
        // every remote consumer unable to find its input, so it is caught here. `size_bytes` is
        // checked whenever it is given, also when no digest could be declared up front (a
        // sha512-only download, or a checksum the digest config does not accept).
        check_downloaded_size(
            expected_size(metadata, self.inner.size_bytes),
            digest.size(),
        )?;

        // The value has the declared digest whenever there is one (see `declared_digest`), also
        // when the size had to come from the download. The checksum verified the content, and the
        // size was checked above. A content-based path is resolved from the value, so it does not
        // depend on whether the HEAD request succeeded. The digest the download computed is under
        // the digest config's preferred algorithm, which need not be the checksum's. It is only
        // used when there is no declared digest.
        let digest = match declared {
            Some(declared) => TrackedFileDigest::new(
                FileDigest::new(declared, digest.size()),
                ctx.digest_config().cas_digest_config(),
            ),
            None => digest,
        };
        let value = ArtifactValue::file(FileMetadata {
            digest,
            is_executable: self.inner.is_executable,
        });
        materializer
            .declare_existing(
                &output_lease,
                vec![DeclareArtifactPayload {
                    path: path.clone(),
                    artifact: value.dupe(),
                }],
            )
            .await?;

        if let Some(metadata) = metadata
            && self.upload_to_cas(ctx, &path, metadata).await?
        {
            self.push_to_asset_api(ctx, metadata).await?;
        }

        Ok((value, ActionExecutionKind::Simple))
    }

    /// Lets the probe in `value_from_cas` find the file on other machines. Returns whether the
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
        let (uris, qualifiers) = self.remote_asset(digest.raw_digest());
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

    /// The URLs and qualifiers that the Remote Asset API knows this download by. `digest` is the
    /// declared checksum that serves as the CAS digest (`declared_digest`).
    fn remote_asset(&self, digest: &RawDigest) -> (Vec<String>, Vec<(String, String)>) {
        let uris = std::iter::once(&self.inner.url)
            .chain(&self.inner.vpnless_url)
            .map(|url| url.to_string())
            .collect();
        let qualifiers = vec![("checksum.sri".to_owned(), subresource_integrity(digest))];
        (uris, qualifiers)
    }

    /// The output's value from the CAS when it holds the content of the declared checksum, else
    /// from a download from the URL.
    async fn value_or_download(
        &self,
        ctx: &dyn ActionExecutionCtx,
    ) -> Result<(ArtifactValue, ActionExecutionKind), ExecuteError> {
        let client = ctx.http_client();
        let url = self.url(client);
        let declared = self.declared_digest(ctx.digest_config());
        let metadata = match declared {
            Some(digest) => {
                self.declared_metadata(client, digest, ctx.digest_config())
                    .await
            }
            None => None,
        };

        let Some(metadata) = &metadata else {
            // A content-based output whose path is not known before the download is written to
            // the placeholder path and reported there, as a run action's output is. Its consumers
            // find it by digest.
            let path = if self.output().get_path().is_content_based_path() {
                self.placeholder_path(ctx)?
            } else {
                ctx.fs().resolve_build(self.output().get_path(), None)?
            };
            let output_lease = ctx
                .materializer()
                .prepare_outputs(vec![path.clone()])
                .await?;
            return Ok(self
                .download(ctx, client, url, declared, None, path, output_lease)
                .await?);
        };
        // A stale miss only costs the download that would otherwise have been skipped.
        if let Some(value) = self
            .value_from_cas(ctx, metadata, NegativeCache::Allowed)
            .await?
        {
            self.push_to_asset_api(ctx, metadata).await?;
            return Ok((value, ActionExecutionKind::Deferred));
        }
        // The path may hold exactly this content from an earlier download. That is checked before
        // the Remote Asset API, which can cost the server a transfer of the file.
        let value = ArtifactValue::file(metadata.dupe());
        let path = self.output_path(ctx, &value)?;
        let output_lease = match ctx
            .materializer()
            .hold_or_take(path.clone(), value.dupe())
            .await?
        {
            HeldContent::Found(_lease) => return Ok((value, ActionExecutionKind::Simple)),
            HeldContent::Missing(lease) => lease,
        };
        // `execute` already asked the Remote Asset API when `size_bytes` is unset.
        if self.inner.size_bytes.is_some()
            && let Some(value) = self
                .value_from_asset_api(ctx, Some(metadata.digest.size()))
                .await?
        {
            return Ok((value, ActionExecutionKind::Deferred));
        }
        Ok(self
            .download(
                ctx,
                client,
                url,
                declared,
                Some(metadata),
                path,
                output_lease,
            )
            .await?)
    }

    /// Execute this action for offline builds (e.g. no network).
    async fn execute_for_offline(
        &self,
        ctx: &mut dyn ActionExecutionCtx,
    ) -> buck2_error::Result<(ActionOutputs, ActionExecutionMetadata)> {
        let outputs = offline::outputs_from_offline_cache(ctx, &[self.output()]).await?;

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

    fn category(&self) -> Category {
        static CATEGORY: LazyLock<Category> = LazyLock::new(|| Category::builtin("download_file"));
        *CATEGORY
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
            None => self.value_from_asset_api(ctx, None).await?,
            Some(_) => None,
        };
        let (value, execution_kind) = match from_asset_api {
            Some(value) => (value, ActionExecutionKind::Deferred),
            None => self.value_or_download(ctx).await?,
        };

        // If we're tracing I/O, get the materializer to copy to the offline cache
        // so we can include it in the offline archive manifest later.
        let io_provider = ctx.io_provider();
        if let Some(tracer) = TracingIoProvider::from_io(io_provider) {
            offline::record_offline_output(ctx, tracer, self.output(), value.dupe())?;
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

    fn output_values(
        &self,
        ctx: &dyn ActionExecutionCtx,
    ) -> buck2_error::Result<Option<ActionOutputs>> {
        let digest_config = ctx.digest_config();
        let (Some(digest), Some(size)) =
            (self.declared_digest(digest_config), self.inner.size_bytes)
        else {
            return Ok(None);
        };
        Ok(Some(ActionOutputs::from_single(
            self.output().get_path().dupe(),
            ArtifactValue::file(FileMetadata {
                digest: TrackedFileDigest::new(
                    FileDigest::new(digest, size),
                    digest_config.cas_digest_config(),
                ),
                is_executable: self.inner.is_executable,
            }),
        )))
    }

    fn supports_output_values(&self) -> bool {
        true
    }
}

/// The Subresource Integrity string of `digest`, a SHA1 or SHA256 checksum. The SRI names of
/// both algorithms are their names in lowercase.
fn subresource_integrity(digest: &RawDigest) -> String {
    format!(
        "{}-{}",
        digest.algorithm().to_string().to_ascii_lowercase(),
        STANDARD.encode(digest.as_bytes())
    )
}

#[cfg(test)]
mod tests {
    use buck2_common::cas_digest::RawDigest;
    use buck2_common::cas_digest::testing;

    use super::*;

    // TODO: This needs proper tests, but right now it's kind of a pain to get the
    //       action framework up and running to test actions
    #[test]
    fn downloads_file() {}

    #[test]
    fn test_subresource_integrity() -> buck2_error::Result<()> {
        // The qualifier of a SHA1 or SHA256 checksum is the lowercase algorithm name and the
        // base64 of the raw checksum. The checksums are of `foo`.
        let sha1 = RawDigest::parse_sha1(b"0beec7b5ea3f0fdbc95d0dd47f3c5bc275da8a33")?;
        let sha256 = RawDigest::parse_sha256(
            b"2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae",
        )?;

        assert_eq!(
            subresource_integrity(&sha1),
            "sha1-C+7Hteo/D9vJXQ3UfzxbwnXaijM="
        );
        assert_eq!(
            subresource_integrity(&sha256),
            "sha256-LCa0a2j/xo/5m0U8HTBBNBNCLXBkg7+g+YpeiGJm564="
        );
        Ok(())
    }

    #[test]
    fn test_check_downloaded_size() {
        // A wrong size is refused, also when the checksum alone cannot name a CAS digest (a
        // sha512-only download).
        let err = check_downloaded_size(Some(6), 7).unwrap_err();
        assert!(err.has_tag(ErrorTag::DownloadSizeMismatch));
        assert!(
            format!("{err:#}").contains("Downloaded size (7) does not match expected size (6)")
        );

        // A right size, or no declared size, is accepted.
        check_downloaded_size(Some(6), 6).unwrap();
        check_downloaded_size(None, 6).unwrap();
    }

    #[test]
    fn test_expected_size() {
        // `size_bytes` is checked whenever it is given, with or without declared metadata (none
        // is declared for a sha512-only download, or a sha256 under a sha1 digest config).
        assert_eq!(expected_size(None, Some(6)), Some(6));
        assert_eq!(expected_size(None, None), None);

        let metadata = FileMetadata {
            digest: TrackedFileDigest::new(
                FileDigest::from_content(b"foobar", testing::sha256()),
                testing::sha256(),
            ),
            is_executable: false,
        };
        // Metadata carries `size_bytes` when that was given; alone it is the HEAD response's size.
        assert_eq!(expected_size(Some(&metadata), Some(6)), Some(6));
        assert_eq!(expected_size(Some(&metadata), None), Some(6));
    }
}
