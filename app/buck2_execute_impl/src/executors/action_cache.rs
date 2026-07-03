/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::ops::ControlFlow;
use std::sync::Arc;

use async_trait::async_trait;
use buck2_action_metadata_proto::REMOTE_DEP_FILE_KEY;
use buck2_action_metadata_proto::RemoteDepFile;
use buck2_core::execution_types::executor_config::RemoteExecutorUseCase;
use buck2_core::fs::artifact_path_resolver::ArtifactFs;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_error::ErrorTag;
use buck2_events::dispatch::span_async;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::execute::action_digest::ActionDigest;
use buck2_execute::execute::action_digest::ActionDigestKind;
use buck2_execute::execute::dep_file_digest::DepFileDigest;
use buck2_execute::execute::kind::CommandExecutionKind;
use buck2_execute::execute::kind::RemoteCommandExecutionDetails;
use buck2_execute::execute::manager::CommandExecutionManager;
use buck2_execute::execute::manager::CommandExecutionManagerExt;
use buck2_execute::execute::output::CommandStdStreams;
use buck2_execute::execute::prepared::ActionCacheHit;
use buck2_execute::execute::prepared::PreparedCommand;
use buck2_execute::execute::prepared::PreparedCommandOptionalExecutor;
use buck2_execute::execute::request::CommandExecutionOutput;
use buck2_execute::execute::result::CommandExecutionMetadata;
use buck2_execute::execute::result::CommandExecutionResult;
use buck2_execute::knobs::ExecutorGlobalKnobs;
use buck2_execute::materialize::materializer::CasDownloadInfo;
use buck2_execute::materialize::materializer::Materializer;
use buck2_execute::re::action_identity::ReActionIdentity;
use buck2_execute::re::error::RemoteExecutionError;
use buck2_execute::re::manager::ManagedRemoteExecutionClient;
use buck2_execute::re::output_trees_download_config::OutputTreesDownloadConfig;
use buck2_execute::re::remote_action_result::ActionCacheResult;
use buck2_execute::re::remote_action_result::RemoteActionResult;
use buck2_execute::re::ttl::re_expiration_from_ttl;
use buck2_hash::BuckMutInsertionMap;
use buck2_util::time_span::TimeSpan;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;
use jiff::SignedDuration;
use jiff::Timestamp;
use prost::Message;
use remote_execution as RE;
use remote_execution::ActionResultResponse;

use crate::executors::caching::digests_only_action;
use crate::executors::caching::digests_only_outputs;
use crate::re::download::CasDownloader;
use crate::re::download::DownloadPhases;
use crate::re::download::DownloadResult;
use crate::re::download::ExtractedArtifacts;
use crate::re::download::download_action_results;
use crate::re::paranoid_download::ParanoidDownloader;

pub struct ActionCacheChecker {
    pub artifact_fs: ArtifactFs,
    pub materializer: Arc<dyn Materializer>,
    pub re_client: ManagedRemoteExecutionClient,
    /// The buck2 invocation's, for what a cache hit materializes; the cache queries themselves
    /// run under `re_client`'s.
    pub invocation_re_use_case: RemoteExecutorUseCase,
    pub re_action_key: Option<String>,
    pub upload_all_actions: bool,
    pub knobs: ExecutorGlobalKnobs,
    pub paranoid: Option<ParanoidDownloader>,
    pub output_trees_download_config: OutputTreesDownloadConfig,
}

enum CacheType {
    ActionCache,
    RemoteDepFileCache(DepFileDigest),
}

impl CacheType {
    fn to_proto(&self) -> buck2_data::CacheType {
        match self {
            CacheType::ActionCache => buck2_data::CacheType::ActionCache,
            CacheType::RemoteDepFileCache(_) => buck2_data::CacheType::RemoteDepFileCache,
        }
    }
}

async fn query_action_cache(
    re_client: &ManagedRemoteExecutionClient,
    cache_type: &CacheType,
    digest: &ActionDigest,
    platform: &RE::Platform,
) -> buck2_error::Result<Option<ActionResultResponse>> {
    span_async(
        buck2_data::ExecutorStageStart {
            stage: Some(
                buck2_data::CacheQuery {
                    action_digest: digest.to_string(),
                    cache_type: cache_type.to_proto().into(),
                }
                .into(),
            ),
        },
        async {
            let mut timings = buck2_data::CacheQueryTimings::default();
            let result = re_client
                .action_cache(digest.dupe(), platform, &mut timings)
                .await;
            let end = buck2_data::ExecutorStageEnd {
                cache_query_error: result.as_ref().err().map(|e| buck2_data::CacheQueryError {
                    error: format!("{e:#}"),
                    re_error_code: e
                        .find_typed_context::<RemoteExecutionError>()
                        .map(|re_err| re_err.code.to_string()),
                }),
                cache_query: Some(timings),
                ..Default::default()
            };
            (result, end)
        },
    )
    .await
}

async fn query_action_cache_and_download_result(
    // Differentiate between regular action cache look up and remote dep file based look up
    cache_type: CacheType,
    artifact_fs: &ArtifactFs,
    materializer: &dyn Materializer,
    re_client: &ManagedRemoteExecutionClient,
    invocation_re_use_case: RemoteExecutorUseCase,
    re_action_key: &Option<String>,
    paranoid: &Option<ParanoidDownloader>,
    action_digest: &ActionDigest,
    command: &PreparedCommand<'_, '_>,
    manager: CommandExecutionManager,
    cancellations: &CancellationContext,
    upload_all_actions: bool,
    details: RemoteCommandExecutionDetails,
    output_trees_download_config: &OutputTreesDownloadConfig,
) -> ControlFlow<CommandExecutionResult, CommandExecutionManager> {
    let request = command.request;
    let action_blobs = &command.prepared_action.action_and_blobs.blobs;
    let digest_config = command.digest_config;

    let digest = match &cache_type {
        CacheType::RemoteDepFileCache(key) => key.dupe().coerce::<ActionDigestKind>(),
        CacheType::ActionCache => action_digest.dupe(),
    };

    let action_cache_response = query_action_cache(
        re_client,
        &cache_type,
        &digest,
        &command.prepared_action.platform,
    )
    .await;

    let identity = None; // TODO(#503): implement this
    if upload_all_actions {
        if let Err(e) = re_client
            .upload(
                artifact_fs.fs(),
                materializer,
                action_blobs,
                ProjectRelativePath::empty(),
                request.paths().input_directory(),
                identity,
            )
            .await
        {
            return ControlFlow::Break(manager.error("upload", e));
        }
    }

    let response = match action_cache_response {
        // A miss would hide that the cache cannot serve this build at all.
        Err(e) if e.has_tag(ErrorTag::ReUnsupportedDigestFunction) => {
            let stage = match cache_type {
                CacheType::ActionCache => "action_cache",
                CacheType::RemoteDepFileCache(_) => "remote_dep_file_cache",
            };
            return ControlFlow::Break(manager.error(stage, e));
        }
        Err(_) => {
            // The action cache is best-effort: a failed query degrades to a
            // miss rather than failing the action, but not silently — the
            // failure is recorded on the CacheQuery span end and counted into
            // the invocation record.
            return ControlFlow::Continue(manager);
        }
        Ok(Some(response)) => response,
        Ok(None) => return ControlFlow::Continue(manager),
    };

    let action_exit_code = response.action_result.exit_code;

    let dep_file_metadata: Option<RemoteDepFile> = match &cache_type {
        CacheType::ActionCache => None,
        CacheType::RemoteDepFileCache(_) => {
            let metadata = response
                .action_result
                .execution_metadata
                .auxiliary_metadata
                .iter()
                .find(|k| k.type_url == REMOTE_DEP_FILE_KEY);

            if metadata.is_none() {
                // No entry found
                return ControlFlow::Continue(manager);
            }
            let dep_file_entry = match RemoteDepFile::decode(metadata.unwrap().value.as_slice()) {
                Ok(entry) => entry,
                Err(e) => {
                    return ControlFlow::Break(manager.error("remote_dep_file", e));
                }
            };
            Some(dep_file_entry)
        }
    };

    let identity = ReActionIdentity::new(
        command.target,
        re_action_key.as_deref(),
        command.request.paths(),
    );

    let response = ActionCacheResult(response, cache_type.to_proto());
    let res = download_action_results(
        request,
        TimeSpan::start_now_with_wall_time(),
        materializer,
        re_client,
        invocation_re_use_case,
        digest_config,
        manager,
        &identity,
        buck2_data::CacheHit {
            action_digest: digest.to_string(),
            action_key: Some(identity.action_key.clone()),
            cache_type: cache_type.to_proto().into(),
        }
        .into(),
        request.paths(),
        request.outputs(),
        details,
        &response,
        paranoid.as_ref(),
        cancellations,
        action_exit_code,
        artifact_fs,
        false,
        false,
        None,
        output_trees_download_config,
    )
    .await;

    let DownloadResult::Result(mut res) = res;
    match &cache_type {
        CacheType::RemoteDepFileCache(key) => {
            tracing::trace!(
                "Found an action result for remote dep file key`{}`, moving onto dep file verification",
                key,
            );
            res.dep_file_metadata = dep_file_metadata;
        }
        CacheType::ActionCache => {
            tracing::info!(
                "Action result is cached, skipping execution of:\n```\n$ {}\n```\n for action `{}`",
                command.request.all_args_str(),
                action_digest,
            );
            res.action_result = Some(response.0.action_result);
        }
    }

    ControlFlow::Break(res)
}

impl ActionCacheChecker {
    /// Computes the output values of `command` from `response` without declaring them in the
    /// materializer.
    async fn extract_outputs(
        &self,
        command: &PreparedCommand<'_, '_>,
        digest: ActionDigest,
        response: &dyn RemoteActionResult,
        expires: Timestamp,
    ) -> buck2_error::Result<(ExtractedArtifacts, CasDownloadInfo)> {
        let identity = ReActionIdentity::new(
            command.target,
            self.re_action_key.as_deref(),
            command.request.paths(),
        );
        let now = Timestamp::now();
        let info = CasDownloadInfo::new_execution(
            digest,
            self.re_client.use_case,
            now,
            expires.duration_since(now).max(SignedDuration::ZERO),
        );
        let artifacts = CasDownloader {
            materializer: self.materializer.as_ref(),
            re_client: &self.re_client,
            digest_config: command.digest_config,
            paranoid: None,
            output_trees_download_config: &self.output_trees_download_config,
        }
        .extract_artifacts(
            &self.artifact_fs,
            &identity,
            command.request.paths(),
            command.request.outputs(),
            response,
            expires,
            &info,
            &mut DownloadPhases::default(),
        )
        .await?;
        Ok((artifacts, info))
    }
}

#[async_trait]
impl PreparedCommandOptionalExecutor for ActionCacheChecker {
    async fn maybe_execute(
        &self,
        command: &PreparedCommand<'_, '_>,
        manager: CommandExecutionManager,
        cancellations: &CancellationContext,
    ) -> ControlFlow<CommandExecutionResult, CommandExecutionManager> {
        if command.request.induced_cache_miss() {
            return ControlFlow::Continue(manager);
        }
        let action_digest = &command.prepared_action.action_and_blobs.action;
        let details = RemoteCommandExecutionDetails::new(
            action_digest.dupe(),
            *command.request.remote_dep_file_key(),
            self.re_client.get_session_id().await.ok(),
            self.re_client.use_case,
            &command.prepared_action.platform,
            false,
        );
        let cache_type = CacheType::ActionCache;
        let manager = manager.with_execution_kind(command_execution_kind_for_cache_type(
            &cache_type,
            details.clone(),
        ));
        query_action_cache_and_download_result(
            cache_type,
            &self.artifact_fs,
            self.materializer.as_ref(),
            &self.re_client,
            self.invocation_re_use_case,
            &self.re_action_key,
            &self.paranoid,
            action_digest,
            command,
            manager,
            cancellations,
            self.upload_all_actions,
            details,
            &self.output_trees_download_config,
        )
        .await
    }

    fn lookups_can_hit(&self) -> bool {
        // On a hit, buck2 doesn't build the inputs of the action, so `upload_all_actions` can't
        // upload them.
        !self.upload_all_actions
    }

    async fn look_up_digests_only(
        &self,
        command: &PreparedCommand<'_, '_>,
    ) -> buck2_error::Result<Option<BuckMutInsertionMap<CommandExecutionOutput, ArtifactValue>>>
    {
        let platform = &command.prepared_action.platform;
        let key = digests_only_action(
            &command.prepared_action.action_and_blobs.action,
            command.digest_config,
        )
        .action;
        let Some(mut response) = self
            .re_client
            .action_cache(key.dupe(), platform, &mut Default::default())
            .await?
        else {
            return Ok(None);
        };
        let Some(outputs) = digests_only_outputs(&response.action_result)? else {
            return Ok(None);
        };
        response.action_result = outputs;
        // The CAS may not hold the output files of the action. An expiration would make a later
        // upload skip a file that the CAS lacks.
        let (artifacts, _) = self
            .extract_outputs(
                command,
                key,
                &ActionCacheResult(response, buck2_data::CacheType::ActionCache),
                Timestamp::UNIX_EPOCH,
            )
            .await?;
        Ok(Some(artifacts.mapped_outputs))
    }

    async fn look_up_normal(
        &self,
        command: &PreparedCommand<'_, '_>,
        manager: CommandExecutionManager,
    ) -> buck2_error::Result<Option<ActionCacheHit>> {
        let execution_time = TimeSpan::start_now_with_wall_time();
        let action_digest = &command.prepared_action.action_and_blobs.action;
        let platform = &command.prepared_action.platform;
        // For a failed result, the build of the action reads the result again and reports the
        // failure.
        let Some(response) = query_action_cache(
            &self.re_client,
            &CacheType::ActionCache,
            action_digest,
            platform,
        )
        .await?
        .filter(|response| response.action_result.exit_code == 0) else {
            return Ok(None);
        };
        let response = ActionCacheResult(response, buck2_data::CacheType::ActionCache);
        let expires = re_expiration_from_ttl(Timestamp::now(), response.ttl(), action_digest);
        let (artifacts, info) = self
            .extract_outputs(command, action_digest.dupe(), &response, expires)
            .await?;
        let details = RemoteCommandExecutionDetails::new(
            action_digest.dupe(),
            *command.request.remote_dep_file_key(),
            self.re_client.get_session_id().await.ok(),
            self.re_client.use_case,
            platform,
            false,
        );
        let result = manager.claim().await.success(
            response.execution_kind(details),
            artifacts.mapped_outputs,
            CommandStdStreams::Remote(response.std_streams(&self.re_client, command.digest_config)),
            CommandExecutionMetadata::from_re_timing(
                response.timing(),
                Some(execution_time.start_time()),
                execution_time.end_now(),
            ),
        );
        Ok(Some(ActionCacheHit {
            result,
            stage: buck2_data::CacheHit {
                action_digest: action_digest.to_string(),
                action_key: Some(
                    ReActionIdentity::new(
                        command.target,
                        self.re_action_key.as_deref(),
                        command.request.paths(),
                    )
                    .action_key,
                ),
                cache_type: buck2_data::CacheType::ActionCache.into(),
            },
            info,
            to_declare: artifacts.to_declare,
            executor_preference: command.request.executor_preference,
            input_files_bytes: command.request.paths().input_files_bytes(),
            allow_dep_file_cache_upload: false,
        }))
    }
}

pub struct RemoteDepFileCacheChecker {
    pub artifact_fs: ArtifactFs,
    pub materializer: Arc<dyn Materializer>,
    pub re_client: ManagedRemoteExecutionClient,
    /// The buck2 invocation's, for what a cache hit materializes; the cache queries themselves
    /// run under `re_client`'s.
    pub invocation_re_use_case: RemoteExecutorUseCase,
    pub re_action_key: Option<String>,
    pub upload_all_actions: bool,
    pub knobs: ExecutorGlobalKnobs,
    pub paranoid: Option<ParanoidDownloader>,
    pub output_trees_download_config: OutputTreesDownloadConfig,
}

#[async_trait]
impl PreparedCommandOptionalExecutor for RemoteDepFileCacheChecker {
    async fn maybe_execute(
        &self,
        command: &PreparedCommand<'_, '_>,
        manager: CommandExecutionManager,
        cancellations: &CancellationContext,
    ) -> ControlFlow<CommandExecutionResult, CommandExecutionManager> {
        // If the remote dep file key is not set, just fallback to the next execution method
        let remote_dep_file_key = match command.request.remote_dep_file_key() {
            None => {
                return ControlFlow::Continue(manager);
            }
            Some(_) if command.request.induced_cache_miss() => {
                return ControlFlow::Continue(manager);
            }
            Some(key) => key.dupe(),
        };

        let cache_type = CacheType::RemoteDepFileCache(remote_dep_file_key);
        let action_digest = remote_dep_file_key.dupe().coerce::<ActionDigestKind>();
        let details = RemoteCommandExecutionDetails::new(
            action_digest.dupe(),
            Some(remote_dep_file_key.dupe()),
            self.re_client.get_session_id().await.ok(),
            self.re_client.use_case,
            &command.prepared_action.platform,
            false,
        );
        let manager = manager.with_execution_kind(command_execution_kind_for_cache_type(
            &cache_type,
            details.clone(),
        ));

        query_action_cache_and_download_result(
            cache_type,
            &self.artifact_fs,
            self.materializer.as_ref(),
            &self.re_client,
            self.invocation_re_use_case,
            &self.re_action_key,
            &self.paranoid,
            &action_digest,
            command,
            manager,
            cancellations,
            self.upload_all_actions,
            details,
            &self.output_trees_download_config,
        )
        .await
    }
}

fn command_execution_kind_for_cache_type(
    cache_type: &CacheType,
    details: RemoteCommandExecutionDetails,
) -> CommandExecutionKind {
    match cache_type {
        CacheType::ActionCache => CommandExecutionKind::ActionCache { details },
        CacheType::RemoteDepFileCache(_) => CommandExecutionKind::RemoteDepFileCache { details },
    }
}
