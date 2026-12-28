use std::collections::HashSet;
use std::path::{Path, PathBuf};

use base64::Engine;
use futures_util::{StreamExt, future::join_all};
use reqwest::header::CONTENT_TYPE;
use reqwest::multipart::{Form, Part};
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::agent;
use crate::attachment::ManagedReference;
use crate::database::Database;
use crate::models::{
    AttachmentKind, MediaAsset, MediaAssetPage, MediaBatchResult, MediaCatalog,
    MediaDownloadProgress, MediaGenerationRequest, MediaKind, MediaModelInfo, MediaStatus,
    MediaVideoOutput, ModelInfo, ProviderProfile, ProviderProtocol, VideoGenerationMode,
};

mod native_media;
use native_media::*;
mod grok_audio;
mod refresh;
#[cfg(test)]
mod video_recovery_tests;
pub(crate) use refresh::MediaRefreshes;

const MAX_PROMPT_CHARS: usize = 32_000;
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_IMAGE_REFERENCE_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const MAX_AUDIO_BYTES: usize = 64 * 1024 * 1024;
const MAX_VIDEO_BYTES: usize = 1024 * 1024 * 1024;
const MAX_JSON_BYTES: usize = 128 * 1024 * 1024;
const VIDEO_STATUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Clone)]
pub struct MediaProvider {
    pub profile: ProviderProfile,
    pub api_key: String,
}

fn bearer_auth_if_present(request: RequestBuilder, provider: &MediaProvider) -> RequestBuilder {
    if provider.api_key.is_empty() {
        request
    } else {
        request.bearer_auth(&provider.api_key)
    }
}

fn gemini_auth_if_present(request: RequestBuilder, provider: &MediaProvider) -> RequestBuilder {
    if provider.api_key.is_empty() {
        request
    } else {
        request
            .bearer_auth(&provider.api_key)
            .header("x-goog-api-key", &provider.api_key)
    }
}

#[derive(Clone)]
pub struct MediaSelection {
    pub provider: MediaProvider,
    pub model: String,
    pub protocol: ProviderProtocol,
}

struct GeneratedBlob {
    bytes: Vec<u8>,
    mime_type: String,
    revised_prompt: Option<String>,
}

struct BlobSource {
    base64: Option<String>,
    url: Option<String>,
    mime_type: Option<String>,
    revised_prompt: Option<String>,
}

struct RemoteVideoJob {
    id: String,
    status: MediaStatus,
    progress: Option<u32>,
    output: Option<MediaVideoOutput>,
    gateway_status: Option<String>,
}

pub async fn discover_catalog(
    client: &Client,
    providers: &[MediaProvider],
    active_profile_id: &str,
) -> MediaCatalog {
    let requests = providers.iter().map(|provider| async move {
        agent::fetch_models(client, provider.profile.clone(), provider.api_key.as_str()).await
    });
    let responses = join_all(requests).await;
    let mut models = Vec::new();
    let mut errors = Vec::new();
    let mut seen = HashSet::new();

    for (provider, response) in providers.iter().zip(responses) {
        let discovered = match response {
            Ok(items) => items,
            Err(error) => {
                errors.push(format!("{}: {error}", provider.profile.name));
                Vec::new()
            }
        };
        // Public Nano Banana aliases may add gemini- / -image around the
        // native catalog ID. Confirm the same model, not merely that another
        // model on this connection offers a Gemini endpoint.
        let native_image_aliases: HashSet<String> = discovered
            .iter()
            .filter(|model| {
                model
                    .protocols
                    .contains(&ProviderProtocol::GeminiGenerateContent)
                    || model.protocol == Some(ProviderProtocol::GeminiGenerateContent)
            })
            .filter(|model| {
                classify_catalog_media_model(model)
                    .iter()
                    .any(|(kind, _)| *kind == MediaKind::Image)
            })
            .map(|model| gemini_image_catalog_id(&model.id))
            .collect();
        for mut model in discovered {
            let id = model.id.trim().trim_start_matches("models/").to_owned();
            if id.is_empty() {
                continue;
            }
            for (kind, rank) in classify_catalog_media_model(&model) {
                if kind == MediaKind::Image
                    && native_image_aliases.contains(&gemini_image_catalog_id(&id))
                    && is_native_gemini_media_family(&id, &kind)
                    && !model
                        .protocols
                        .contains(&ProviderProtocol::GeminiGenerateContent)
                {
                    model
                        .protocols
                        .push(ProviderProtocol::GeminiGenerateContent);
                }
                let protocol = preferred_media_protocol(&model, &kind, &provider.profile.protocol);
                if seen.insert((provider.profile.id.clone(), kind.clone(), id.clone())) {
                    models.push(MediaModelInfo {
                        id: id.clone(),
                        profile_id: provider.profile.id.clone(),
                        profile_name: provider.profile.name.clone(),
                        protocol: protocol.clone(),
                        kind,
                        rank,
                        recommended: false,
                    });
                }
            }
        }
    }

    mark_recommended_models(&mut models, active_profile_id);

    models.sort_by(|left, right| {
        // Keep video choices in discovery order, including custom relay aliases.
        if left.kind == MediaKind::Video && right.kind == MediaKind::Video {
            return std::cmp::Ordering::Equal;
        }
        media_kind_order(&left.kind)
            .cmp(&media_kind_order(&right.kind))
            .then_with(|| right.recommended.cmp(&left.recommended))
            .then_with(|| {
                (right.profile_id == active_profile_id).cmp(&(left.profile_id == active_profile_id))
            })
            .then_with(|| right.rank.cmp(&left.rank))
            .then_with(|| left.profile_name.cmp(&right.profile_name))
            .then_with(|| left.id.cmp(&right.id))
    });
    MediaCatalog { models, errors }
}

fn mark_recommended_models(models: &mut [MediaModelInfo], active_profile_id: &str) {
    for model in models.iter_mut() {
        model.recommended = false;
    }
    // Preserve the overall recommendation and also expose a useful default
    // within each new media platform, even when other providers are connected.
    for (kind, family) in [
        (MediaKind::Image, None),
        (MediaKind::Video, None),
        (MediaKind::Audio, None),
        (MediaKind::Image, Some("minimax")),
        (MediaKind::Video, Some("minimax")),
        (MediaKind::Video, Some("seedance")),
    ] {
        let preferred = models
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                item.kind == kind
                    && match family {
                        Some("minimax") => {
                            is_minimax_image_model(&item.id) || is_minimax_video_model(&item.id)
                        }
                        Some("seedance") => is_seedance_video_model(&item.id),
                        _ => true,
                    }
            })
            .max_by(|(_, left), (_, right)| {
                left.rank
                    .cmp(&right.rank)
                    .then_with(|| {
                        (left.profile_id == active_profile_id)
                            .cmp(&(right.profile_id == active_profile_id))
                    })
                    .then_with(|| right.profile_name.cmp(&left.profile_name))
                    .then_with(|| right.id.cmp(&left.id))
            })
            .map(|(index, _)| index);
        if let Some(index) = preferred {
            models[index].recommended = true;
        }
    }
}

pub fn selection_candidates(
    providers: &[MediaProvider],
    catalog: &MediaCatalog,
    request: &MediaGenerationRequest,
) -> Vec<MediaSelection> {
    let mut selections = Vec::new();
    let mut seen = HashSet::new();
    for model in &catalog.models {
        if model.kind != request.kind
            || request
                .profile_id
                .as_deref()
                .is_some_and(|id| id != model.profile_id)
            || request
                .model
                .as_deref()
                .is_some_and(|id| id.trim_start_matches("models/") != model.id)
        {
            continue;
        }
        if let Some(provider) = providers
            .iter()
            .find(|provider| provider.profile.id == model.profile_id)
            && seen.insert((model.profile_id.clone(), model.id.clone()))
        {
            selections.push(MediaSelection {
                provider: provider.clone(),
                model: model.id.clone(),
                protocol: model.protocol.clone(),
            });
        }
    }

    if selections.is_empty()
        && let Some(model) = request
            .model
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    {
        for provider in providers.iter().filter(|provider| {
            request
                .profile_id
                .as_deref()
                .is_none_or(|id| id == provider.profile.id)
        }) {
            selections.push(MediaSelection {
                provider: provider.clone(),
                model: model.trim_start_matches("models/").to_owned(),
                protocol: request
                    .protocol
                    .clone()
                    .unwrap_or_else(|| provider.profile.protocol.clone()),
            });
        }
    }
    selections
}

#[cfg_attr(not(test), allow(dead_code))]
pub async fn generate_batch(
    client: &Client,
    storage: &Path,
    database: &Database,
    selection: &MediaSelection,
    request: &MediaGenerationRequest,
    thread_id: Option<&str>,
    references: &[ManagedReference],
) -> Result<MediaBatchResult, String> {
    generate_batch_with_mask(
        client, storage, database, selection, request, thread_id, references, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn generate_batch_with_mask(
    client: &Client,
    storage: &Path,
    database: &Database,
    selection: &MediaSelection,
    request: &MediaGenerationRequest,
    thread_id: Option<&str>,
    references: &[ManagedReference],
    mask: Option<&ManagedReference>,
) -> Result<MediaBatchResult, String> {
    validate_request(request, references, mask)?;
    validate_model_request(&selection.model, request, references)?;
    let batch_id = uuid::Uuid::new_v4().simple().to_string();
    match request.kind {
        MediaKind::Image => {
            generate_images(
                client, storage, database, selection, request, thread_id, references, mask,
                batch_id,
            )
            .await
        }
        MediaKind::Audio => {
            generate_audio(
                client, database, storage, selection, request, thread_id, batch_id,
            )
            .await
        }
        MediaKind::Video => {
            generate_videos(
                database, client, selection, request, thread_id, references, batch_id,
            )
            .await
        }
    }
}

pub fn list_assets(
    database: &Database,
    storage: &Path,
    limit: usize,
) -> Result<Vec<MediaAsset>, String> {
    database
        .list_media_assets(limit)?
        .into_iter()
        .map(|asset| enrich_asset(storage, asset))
        .collect()
}

pub fn list_assets_page(
    database: &Database,
    storage: &Path,
    kind: &MediaKind,
    limit: usize,
    offset: usize,
    filter: &crate::models::MediaHistoryFilter,
) -> Result<MediaAssetPage, String> {
    let mut page = database.list_media_assets_page(kind, limit, offset, filter)?;
    page.assets = page
        .assets
        .into_iter()
        .map(|asset| enrich_asset(storage, asset))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(page)
}

pub fn get_asset(
    database: &Database,
    storage: &Path,
    id: &str,
) -> Result<Option<MediaAsset>, String> {
    database
        .get_media_asset(id)?
        .map(|asset| enrich_asset(storage, asset))
        .transpose()
}

pub fn delete_asset(database: &Database, storage: &Path, id: &str) -> Result<bool, String> {
    let Some(asset) = database.delete_media_asset(id)? else {
        return Ok(false);
    };
    if let Some(file_name) = asset.file_name {
        let path = safe_media_path(storage, &file_name)?;
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Could not delete media file: {error}")),
        }
    }
    Ok(true)
}

pub async fn export_asset(
    database: &Database,
    storage: &Path,
    id: &str,
    destination: &Path,
) -> Result<PathBuf, String> {
    if !destination.is_absolute() || destination.file_name().is_none() {
        return Err("Choose an absolute destination file for the media export".to_owned());
    }
    let asset = database
        .get_media_asset(id)?
        .ok_or_else(|| "Media asset was not found".to_owned())?;
    if asset.status != MediaStatus::Completed {
        return Err("Only completed media can be exported".to_owned());
    }
    let file_name = asset
        .file_name
        .as_deref()
        .ok_or_else(|| "Completed media has no managed file".to_owned())?;
    let source = safe_media_path(storage, file_name)?;
    let metadata = tokio::fs::metadata(&source)
        .await
        .map_err(|error| format!("Could not read media file for export: {error}"))?;
    if !metadata.is_file() {
        return Err("The managed media output is not a file".to_owned());
    }
    if source == destination {
        return Ok(destination.to_path_buf());
    }
    tokio::fs::copy(&source, destination)
        .await
        .map_err(|error| format!("Could not export media file: {error}"))?;
    Ok(destination.to_path_buf())
}

#[cfg(test)]
pub async fn refresh_asset(
    client: &Client,
    storage: &Path,
    database: &Database,
    provider: &MediaProvider,
    asset: MediaAsset,
) -> Result<MediaAsset, String> {
    refresh_asset_with_updates(client, storage, database, provider, asset, &|_| {}).await
}

async fn refresh_asset_with_updates(
    client: &Client,
    storage: &Path,
    database: &Database,
    provider: &MediaProvider,
    mut asset: MediaAsset,
    on_update: &(dyn Fn(&MediaAsset) + Send + Sync),
) -> Result<MediaAsset, String> {
    if asset.kind != MediaKind::Video
        || matches!(asset.status, MediaStatus::Completed | MediaStatus::Failed)
    {
        return enrich_asset(storage, asset);
    }
    let remote_id = asset
        .remote_id
        .clone()
        .ok_or_else(|| "Video job has no provider job ID".to_owned())?;
    let result = if let Some(output) = asset.video_output.clone() {
        Ok(VideoPoll::Ready(output))
    } else if (matches!(
        provider.profile.protocol,
        ProviderProtocol::GeminiGenerateContent
    ) || asset
        .remote_id
        .as_deref()
        .is_some_and(|id| id.starts_with("operations/")))
        && is_gemini_video_model(&asset.model)
    {
        poll_gemini_video(client, provider, &remote_id).await
    } else {
        if is_minimax_video_model(&asset.model) && uses_direct_minimax_media(provider) {
            poll_minimax_video(client, provider, &remote_id).await
        } else {
            poll_openai_video(
                client,
                provider,
                &remote_id,
                is_minimax_video_model(&asset.model) || is_seedance_video_model(&asset.model),
            )
            .await
        }
    };
    let result = match result {
        Ok(VideoPoll::Ready(output)) => {
            // Commit upstream completion before transferring bytes. A failed
            // download retries this output, even after an application restart.
            asset.video_output = Some(output.clone());
            asset.status = MediaStatus::InProgress;
            asset.gateway_status = None;
            asset.progress = Some(100);
            asset.download_progress = Some(MediaDownloadProgress {
                received_bytes: 0,
                total_bytes: None,
            });
            asset.error = None;
            asset.updated_at = now_millis();
            database.save_media_asset(&asset)?;
            on_update(&asset);
            let progress_asset = asset.clone();
            download_video_output(
                client,
                provider,
                &asset.model,
                &remote_id,
                &output,
                &|progress| {
                    let mut update = progress_asset.clone();
                    update.download_progress = Some(progress);
                    on_update(&update);
                },
            )
            .await
        }
        other => other,
    };
    let now = now_millis();
    match result {
        Ok(VideoPoll::Pending {
            status,
            progress,
            gateway_status,
            error,
        }) => {
            asset.status = status;
            asset.progress = progress;
            asset.gateway_status = gateway_status;
            asset.error = error;
            asset.updated_at = now;
        }
        Ok(VideoPoll::Completed { bytes, mime_type }) => {
            let extension = extension_for_mime(&mime_type, MediaKind::Video);
            let file_name = format!("{}.{}", asset.id, extension);
            let path = write_media_file(storage, &file_name, &bytes).await?;
            asset.status = MediaStatus::Completed;
            asset.video_output = None;
            asset.download_progress = None;
            asset.gateway_status = None;
            asset.progress = Some(100);
            asset.mime_type = Some(mime_type);
            asset.file_name = Some(file_name);
            asset.file_path = Some(path.to_string_lossy().into_owned());
            asset.error = None;
            asset.updated_at = now;
        }
        Ok(VideoPoll::Failed { error }) => {
            asset.status = MediaStatus::Failed;
            asset.error = Some(error);
            asset.updated_at = now;
        }
        Ok(VideoPoll::Ready(_)) => unreachable!("output was already resolved"),
        Err(error) => {
            // Direct providers use expiring signed URLs. Refresh the URL after a
            // transfer failure, without losing known completion or resubmitting.
            let renewed = match asset.video_output.as_ref() {
                Some(MediaVideoOutput::MiniMax { .. }) => {
                    poll_minimax_video(client, provider, &remote_id).await.ok()
                }
                Some(MediaVideoOutput::Gemini { .. }) => {
                    poll_gemini_video(client, provider, &remote_id).await.ok()
                }
                _ => None,
            };
            if let Some(VideoPoll::Ready(output)) = renewed {
                asset.video_output = Some(output);
                database.save_media_asset(&asset)?;
            }
            return Err(error);
        }
    }
    database.save_media_asset(&asset)?;
    on_update(&asset);
    enrich_asset(storage, asset)
}

enum VideoPoll {
    Pending {
        status: MediaStatus,
        progress: Option<u32>,
        gateway_status: Option<String>,
        error: Option<String>,
    },
    Ready(MediaVideoOutput),
    Completed {
        bytes: Vec<u8>,
        mime_type: String,
    },
    Failed {
        error: String,
    },
}

fn classify_media_model(model: &str) -> Vec<(MediaKind, i64)> {
    let id = model
        .trim()
        .trim_start_matches("models/")
        .to_ascii_lowercase();
    // Recognize output families, not the absence of an "-image" suffix.
    // Exclude transcription, and resolve speech/video before image aliases.
    if id.contains("transcri") || id.contains("speech-to-text") || id.contains("whisper") {
        return Vec::new();
    }
    if id.contains("tts") || id.contains("text-to-speech") || id.contains("speech-generation") {
        return vec![(MediaKind::Audio, audio_rank(&id))];
    }
    if id.contains("video")
        || id.contains("sora")
        || id.contains("veo")
        || id.contains("hailuo")
        || id.starts_with("magi-2.0")
        || id.split_once("seedance").is_some_and(|(_, suffix)| {
            // Named aliases are discoverable. Versioned IDs use the native family's boundary checks.
            !suffix
                .trim_start_matches('-')
                .starts_with(|c: char| c.is_ascii_digit())
        })
        || is_minimax_video_model(&id)
        || is_seedance_video_model(&id)
    {
        return vec![(MediaKind::Video, video_rank(&id))];
    }
    if !id.contains("video")
        && (id.contains("image")
            || id.contains("seedream")
            || id.contains("novelai")
            || id.contains("nano-banana")
            || id.contains("dall-e")
            || is_grok_image_model(&id))
    {
        return vec![(MediaKind::Image, image_rank(&id))];
    }
    Vec::new()
}

fn classify_catalog_media_model(model: &ModelInfo) -> Vec<(MediaKind, i64)> {
    let mut kinds = classify_media_model(&model.id);
    // Image *input* support does not imply image generation. Explicit output
    // metadata wins over a name heuristic; catalogs without it keep aliases.
    if !model.output_modalities.is_empty() {
        kinds.retain(|(kind, _)| {
            let output = match kind {
                MediaKind::Image => "image",
                MediaKind::Video => "video",
                MediaKind::Audio => "audio",
            };
            model
                .output_modalities
                .iter()
                .any(|value| value.trim().eq_ignore_ascii_case(output))
        });
    }
    kinds
}

fn preferred_media_protocol(
    model: &ModelInfo,
    kind: &MediaKind,
    configured_protocol: &ProviderProtocol,
) -> ProviderProtocol {
    let gemini = ProviderProtocol::GeminiGenerateContent;
    let gemini_available = model.protocols.contains(&gemini)
        || model
            .protocol
            .as_ref()
            .is_some_and(|protocol| protocol == &gemini);
    if gemini_available && is_native_gemini_media_family(&model.id, kind) {
        return gemini;
    }
    if model.protocols.contains(configured_protocol) {
        return configured_protocol.clone();
    }
    model
        .protocol
        .clone()
        .or_else(|| model.protocols.first().cloned())
        .unwrap_or_else(|| configured_protocol.clone())
}

fn is_native_gemini_media_family(model: &str, kind: &MediaKind) -> bool {
    let id = model.trim_start_matches("models/").to_ascii_lowercase();
    match kind {
        MediaKind::Image => {
            id.contains("gemini") || id.contains("imagen") || id.contains("nano-banana")
        }
        MediaKind::Video => id.starts_with("veo"),
        MediaKind::Audio => id.contains("gemini"),
    }
}

fn gemini_image_catalog_id(model: &str) -> String {
    let id = model.trim().to_ascii_lowercase();
    let id = id.trim_start_matches("models/");
    let banana = id.strip_prefix("gemini-").unwrap_or(id);
    if banana.starts_with("nano-banana") {
        banana.strip_suffix("-image").unwrap_or(banana).to_owned()
    } else {
        id.to_owned()
    }
}

fn image_rank(id: &str) -> i64 {
    let normalized = native_model_base_id(id);
    let id = normalized.as_str();
    let family = if id.ends_with("gpt-image-2.5-sunburst") {
        10_500_000_000
    } else if id == "gpt-image-2" || id.ends_with("/gpt-image-2") {
        9_900_000_000
    } else if id.starts_with("gpt-image-2-") {
        9_800_000_000
    } else if id.contains("gpt-image-1.5") {
        9_500_000_000
    } else if id.contains("gpt-image-1") {
        9_000_000_000
    } else if id.contains("gemini-3.1-flash-lite-image") {
        8_700_000_000
    } else if id.contains("gemini-3.1") {
        8_800_000_000
    } else if id.contains("gemini-3") {
        8_600_000_000
    } else if id.contains("imagen-4") {
        8_400_000_000
    } else if id.contains("gemini-2.5") {
        8_200_000_000
    } else if id.contains("imagen-3") {
        8_000_000_000
    } else if id.starts_with("grok-imagine-image-quality") {
        8_100_000_000
    } else if id.starts_with("grok-imagine-image") {
        8_000_000_000
    } else if is_grok_image_model(id) {
        7_900_000_000
    } else if id == "image-01" {
        7_500_000_000
    } else if id == "image-01-live" {
        7_400_000_000
    } else if id.contains("dall-e-3") {
        7_000_000_000
    } else {
        6_000_000_000
    };
    family + numeric_version_score(id)
}

fn audio_rank(id: &str) -> i64 {
    let family = if id.contains("gpt-4o-mini-tts") {
        9_500_000_000
    } else if id.contains("gemini-2.5") && id.contains("tts") {
        9_200_000_000
    } else if id.contains("tts-1-hd") {
        8_500_000_000
    } else if id.contains("tts-1") {
        8_000_000_000
    } else {
        7_000_000_000
    };
    family + numeric_version_score(id)
}

fn video_rank(id: &str) -> i64 {
    let normalized = native_model_base_id(id);
    let id = normalized.as_str();
    let family = if id.contains("sora-2-pro") {
        9_800_000_000
    } else if id == "sora-2" || id.starts_with("sora-2-") {
        9_600_000_000
    } else if id.contains("veo-3.1") {
        9_400_000_000
    } else if id.contains("veo-3") {
        9_200_000_000
    } else if id.contains("veo-2") {
        8_500_000_000
    } else if id.contains("grok-imagine-video-1.5") {
        9_100_000_000
    } else if id.starts_with("grok-imagine-video") {
        8_900_000_000
    } else if id == "seedance-2.5" {
        7_900_000_000
    } else if matches!(id, "seedance-2" | "seedance-2.0") {
        7_800_000_000
    } else if id == "minimax-h3" {
        7_700_000_000
    } else if id == "minimax-h3-max" {
        7_600_000_000
    } else if id.contains("sora") {
        8_000_000_000
    } else {
        7_000_000_000
    };
    family + numeric_version_score(id)
}

fn numeric_version_score(id: &str) -> i64 {
    let groups = id
        .split(|character: char| !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<i64>().ok())
        .collect::<Vec<_>>();
    groups
        .into_iter()
        .rev()
        .take(4)
        .rev()
        .fold(0_i64, |score, part| {
            score.saturating_mul(10_000).saturating_add(part.min(9_999))
        })
        .min(99_999_999)
}

fn media_kind_order(kind: &MediaKind) -> u8 {
    match kind {
        MediaKind::Image => 0,
        MediaKind::Video => 1,
        MediaKind::Audio => 2,
    }
}

fn validate_request(
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
    mask: Option<&ManagedReference>,
) -> Result<(), String> {
    let prompt = request.prompt.trim();
    if prompt.is_empty() || prompt.chars().count() > MAX_PROMPT_CHARS {
        return Err("Media prompts must contain 1-32,000 characters".to_owned());
    }
    let maximum = match request.kind {
        MediaKind::Image => 8,
        MediaKind::Video => 4,
        MediaKind::Audio => 4,
    };
    if request.count == 0 || request.count > maximum {
        return Err(format!("This media request supports 1-{maximum} outputs"));
    }
    if let Some(target) = request.edit_source_image_number
        && (request.kind != MediaKind::Image || target == 0 || references.is_empty())
    {
        return Err(
            "Image edit target requires a positive source number and a source attachment"
                .to_owned(),
        );
    }
    match request.kind {
        MediaKind::Image => {
            if references
                .iter()
                .any(|reference| reference.kind != AttachmentKind::Image)
            {
                return Err("Image generation accepts image references only".to_owned());
            }
            let total = references
                .iter()
                .map(|item| item.bytes.len())
                .sum::<usize>();
            if references.len() > 8 || total > MAX_IMAGE_REFERENCE_TOTAL_BYTES {
                return Err("Reference images are limited to 8 files and 64 MiB total".to_owned());
            }
            if let Some(mask) = mask {
                if references.is_empty() {
                    return Err("Masked image editing requires a source image".to_owned());
                }
                if mask.kind != AttachmentKind::Image
                    || !mask.mime_type.eq_ignore_ascii_case("image/png")
                {
                    return Err("Image edit masks must be PNG images".to_owned());
                }
                if mask.bytes.len() > 50 * 1024 * 1024 {
                    return Err("Image edit masks may be at most 50 MiB".to_owned());
                }
            }
        }
        MediaKind::Audio => {
            if !references.is_empty() || mask.is_some() {
                return Err(
                    "Audio generation does not accept reference attachments or masks".to_owned(),
                );
            }
        }
        MediaKind::Video => {
            if mask.is_some() {
                return Err("Video generation does not accept image masks".to_owned());
            }
            validate_video_references(request, references)?;
        }
    }
    Ok(())
}

fn validate_video_references(
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
) -> Result<(), String> {
    let total = references
        .iter()
        .map(|reference| reference.bytes.len())
        .sum::<usize>();
    if total > 1024 * 1024 * 1024 {
        return Err("Video reference attachments may total at most 1 GiB".to_owned());
    }
    if (!request.reference_urls.is_empty()
        || !request.reference_video_urls.is_empty()
        || !request.reference_audio_urls.is_empty())
        && !references.is_empty()
    {
        return Err(
            "Choose either public reference URLs or local reference files, not both".to_owned(),
        );
    }
    for url in &request.reference_urls {
        validate_public_reference_url(url)?;
    }
    let count = references.len()
        + request.reference_urls.len()
        + request.reference_video_urls.len()
        + request.reference_audio_urls.len();
    let all_images = references
        .iter()
        .all(|item| item.kind == AttachmentKind::Image);
    match request.video_mode {
        VideoGenerationMode::Text if count != 0 => {
            return Err("Text-to-video cannot include references".to_owned());
        }
        VideoGenerationMode::Image
            if count != 1
                || !all_images
                || !request.reference_video_urls.is_empty()
                || !request.reference_audio_urls.is_empty() =>
        {
            return Err("First-frame generation requires one image".to_owned());
        }
        VideoGenerationMode::FirstLast
            if count != 2
                || !all_images
                || !request.reference_video_urls.is_empty()
                || !request.reference_audio_urls.is_empty() =>
        {
            return Err(
                "First/last-frame generation requires two images, first frame then last frame"
                    .to_owned(),
            );
        }
        VideoGenerationMode::Reference
            if count == 0
                || count > 70
                || references.iter().any(|r| {
                    !matches!(
                        r.kind,
                        AttachmentKind::Image | AttachmentKind::Video | AttachmentKind::Audio
                    )
                }) =>
        {
            return Err(
                "Reference generation requires at least one valid media reference".to_owned(),
            );
        }
        VideoGenerationMode::Video
            if references.len() != 1
                || references[0].kind != AttachmentKind::Video
                || references[0].mime_type != "video/mp4"
                || total > 64 * 1024 * 1024
                || !request.reference_urls.is_empty()
                || !request.reference_video_urls.is_empty()
                || !request.reference_audio_urls.is_empty() =>
        {
            return Err("Video editing requires exactly one local MP4 source video".to_owned());
        }
        _ => {}
    }
    Ok(())
}

fn validate_model_request(
    model: &str,
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
) -> Result<(), String> {
    if request.kind == MediaKind::Image
        && request
            .background
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case("transparent"))
        && model.to_ascii_lowercase().contains("gpt-image-2")
    {
        return Err(
            "gpt-image-2 does not support a transparent background. Use background=auto/opaque, or select a transparency-capable image model such as gpt-image-1.5."
                .to_owned(),
        );
    }
    if request.kind == MediaKind::Video {
        let normalized = model.trim_start_matches("models/").to_ascii_lowercase();
        if is_minimax_video_model(model) || is_seedance_video_model(model) {
            return validate_native_video_request(model, request, references);
        }
        if !request.reference_video_urls.is_empty()
            || !request.reference_audio_urls.is_empty()
            || (request.video_mode == VideoGenerationMode::Reference
                && references.iter().any(|r| r.kind != AttachmentKind::Image))
        {
            return Err(
                "Video and audio references require a XiaoK-compatible video model".to_owned(),
            );
        }
        if !request.reference_urls.is_empty()
            || request.video_mode == VideoGenerationMode::FirstLast
        {
            return Err(
                "The selected video model does not support these reference modes".to_owned(),
            );
        }
        if !is_grok_video_model(model) {
            if request.video_mode != VideoGenerationMode::Text || !references.is_empty() {
                return Err(
                    "Reference images and videos are currently supported only by Grok Imagine video models"
                        .to_owned(),
                );
            }
            return Ok(());
        }
        if request.video_mode == VideoGenerationMode::Reference
            && (references.len() > 7 || request.seconds.is_some_and(|value| value > 10))
        {
            return Err("Grok references support at most 7 images and 10 seconds".to_owned());
        }
        let is_15 = normalized.contains("grok-imagine-video-1.5");
        if is_15 && request.video_mode != VideoGenerationMode::Image {
            return Err(
                "grok-imagine-video-1.5 currently requires image-to-video mode with one source image"
                    .to_owned(),
            );
        }
        if let Some(resolution) = request
            .video_resolution
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let supported = matches!(resolution.to_ascii_lowercase().as_str(), "480p" | "720p")
                || (is_15 && resolution.eq_ignore_ascii_case("1080p"));
            if !supported {
                return Err(if is_15 {
                    "Grok Imagine Video 1.5 resolution must be 480p, 720p, or 1080p".to_owned()
                } else {
                    "Grok Imagine Video resolution must be 480p or 720p".to_owned()
                });
            }
        }
        if request
            .video_aspect_ratio
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_some_and(|ratio| !matches!(ratio, "16:9" | "9:16"))
        {
            return Err("Grok video aspect ratio must be 16:9 or 9:16".to_owned());
        }
    }
    Ok(())
}

pub fn prompt_requests_transparency(prompt: &str) -> bool {
    let normalized = prompt.to_ascii_lowercase();
    [
        "transparent background",
        "transparent png",
        "alpha channel",
        "no background",
        "background removal",
        "remove the background",
        "cutout",
    ]
    .iter()
    .any(|term| normalized.contains(term))
        || [
            "透明背景",
            "背景透明",
            "透明底",
            "无背景",
            "去除背景",
            "移除背景",
            "抠图",
        ]
        .iter()
        .any(|term| prompt.contains(term))
}

#[allow(clippy::too_many_arguments)]
async fn generate_images(
    client: &Client,
    storage: &Path,
    database: &Database,
    selection: &MediaSelection,
    request: &MediaGenerationRequest,
    thread_id: Option<&str>,
    references: &[ManagedReference],
    mask: Option<&ManagedReference>,
    batch_id: String,
) -> Result<MediaBatchResult, String> {
    let native_gemini = matches!(selection.protocol, ProviderProtocol::GeminiGenerateContent)
        && !is_grok_image_model(&selection.model);
    if mask.is_some() && native_gemini {
        return Err(
            "The selected native Gemini image route does not support explicit edit masks"
                .to_owned(),
        );
    }
    // Some OpenAI-compatible relays expose the Images API but reject `n > 1`
    // when they translate it to an upstream image tool. Fan out single-output
    // requests so "outputs each" works consistently for generations and edits.
    let mut provider_request = request.clone();
    provider_request.count = 1;
    let calls = (0..request.count).map(|_| async {
        if is_minimax_image_model(&selection.model) {
            call_minimax_image(
                client,
                &selection.provider,
                &selection.model,
                &provider_request,
                references,
                mask,
            )
            .await
        } else if native_gemini {
            call_gemini_image(
                client,
                &selection.provider,
                &selection.model,
                &provider_request,
                references,
            )
            .await
        } else {
            call_openai_images(
                client,
                &selection.provider,
                &selection.model,
                &provider_request,
                references,
                mask,
            )
            .await
        }
    });
    let results = join_all(calls).await;

    let mut assets = Vec::new();
    let mut errors = Vec::new();
    for result in results {
        match result {
            Ok(blobs) => {
                for blob in blobs {
                    match save_completed_blob(
                        database, storage, selection, request, thread_id, &batch_id, blob,
                    )
                    .await
                    {
                        Ok(asset) => assets.push(asset),
                        Err(error) => errors.push(error),
                    }
                }
            }
            Err(error) => errors.push(error),
        }
    }
    if assets.is_empty() {
        return Err(if errors.is_empty() {
            "The provider returned no usable images".to_owned()
        } else {
            errors.join("; ")
        });
    }
    Ok(MediaBatchResult {
        batch_id,
        assets,
        errors,
    })
}

async fn call_openai_images(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
    mask: Option<&ManagedReference>,
) -> Result<Vec<GeneratedBlob>, String> {
    let prompt = image_reference_prompt(request, references.len());
    let grok = is_grok_image_model(model);
    let result = if references.is_empty() {
        let url = agent::endpoint(&provider.profile.base_url, "/v1/images/generations")?;
        let mut body = json!({
            "model": model,
            "prompt": prompt,
            "n": request.count,
            "response_format": "b64_json"
        });
        if grok {
            insert_grok_image_options(&mut body, request);
        } else {
            insert_optional_string(&mut body, "size", request.size.as_deref());
            insert_optional_string(&mut body, "quality", request.quality.as_deref());
            insert_optional_string(&mut body, "output_format", request.output_format.as_deref());
            insert_optional_string(&mut body, "background", request.background.as_deref());
        }
        send_json(bearer_auth_if_present(client.post(url), provider).json(&body)).await
    } else if grok {
        if mask.is_some() {
            return Err("Grok image editing does not support explicit PNG masks".to_owned());
        }
        if references.len() > 3 {
            return Err("Grok image editing supports at most 3 reference images".to_owned());
        }
        let url = agent::endpoint(&provider.profile.base_url, "/v1/images/edits")?;
        let mut body = json!({
            "model": model,
            "prompt": prompt,
            "n": request.count,
            "response_format": "b64_json"
        });
        insert_grok_image_options(&mut body, request);
        let images = references
            .iter()
            .map(|image| {
                json!({
                    "url": format!(
                        "data:{};base64,{}",
                        image.mime_type,
                        base64::engine::general_purpose::STANDARD.encode(&image.bytes)
                    ),
                    "type": "image_url"
                })
            })
            .collect::<Vec<_>>();
        if images.len() == 1 {
            body["image"] = images.into_iter().next().unwrap_or_default();
        } else {
            body["images"] = Value::Array(images);
        }
        send_json(bearer_auth_if_present(client.post(url), provider).json(&body)).await
    } else {
        let url = agent::endpoint(&provider.profile.base_url, "/v1/images/edits")?;
        let mut form = Form::new()
            .text("model", model.to_owned())
            .text("prompt", prompt)
            .text("n", request.count.to_string())
            .text("response_format", "b64_json".to_owned());
        for (name, value) in [
            ("size", request.size.as_deref()),
            ("quality", request.quality.as_deref()),
            ("output_format", request.output_format.as_deref()),
            ("background", request.background.as_deref()),
        ] {
            if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
                form = form.text(name, value.to_owned());
            }
        }
        for image in references {
            let part = Part::bytes(image.bytes.clone())
                .file_name(image.file_name.clone())
                .mime_str(&image.mime_type)
                .map_err(|error| format!("Invalid reference image MIME type: {error}"))?;
            form = form.part("image", part);
        }
        if let Some(mask) = mask {
            let part = Part::bytes(mask.bytes.clone())
                .file_name(mask.file_name.clone())
                .mime_str("image/png")
                .map_err(|error| format!("Invalid image mask MIME type: {error}"))?;
            form = form.part("mask", part);
        }
        send_json(bearer_auth_if_present(client.post(url), provider).multipart(form)).await
    };

    let value = match result {
        Ok(value) => value,
        Err(primary_error)
            if references.is_empty()
                && (model.to_ascii_lowercase().contains("gemini")
                    || model.to_ascii_lowercase().contains("imagen")
                    || model.to_ascii_lowercase().contains("nano-banana")) =>
        {
            call_openai_chat_image(client, provider, model, request)
                .await
                .map_err(|fallback_error| {
                    format!(
                        "Image endpoint failed: {primary_error}; chat image fallback failed: {fallback_error}"
                    )
                })?
        }
        Err(error) => return Err(error),
    };
    resolve_image_sources(client, parse_image_sources(&value)?).await
}

async fn call_openai_chat_image(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    request: &MediaGenerationRequest,
) -> Result<Value, String> {
    let url = agent::endpoint(&provider.profile.base_url, "/v1/chat/completions")?;
    let prompt = effective_image_prompt(request);
    let mut body = json!({
        "model": model,
        "messages": [{ "role": "user", "content": prompt }],
        "modalities": ["text", "image"],
        "n": request.count
    });
    let mut image_config = serde_json::Map::new();
    if let Some(ratio) = request.size.as_deref().and_then(gemini_aspect_ratio) {
        image_config.insert("aspect_ratio".to_owned(), json!(ratio));
    }
    if let Some(size) = request.quality.as_deref().and_then(gemini_image_size) {
        image_config.insert("image_size".to_owned(), json!(size));
    }
    if !image_config.is_empty() {
        body["image_config"] = Value::Object(image_config);
    }
    send_json(bearer_auth_if_present(client.post(url), provider).json(&body)).await
}

async fn call_gemini_image(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
) -> Result<Vec<GeneratedBlob>, String> {
    let model = validate_model_segment(model)?;
    if is_imagen_model(model) {
        return call_imagen_image(client, provider, model, request, references).await;
    }
    let url = agent::gemini_endpoint(
        &provider.profile.base_url,
        &format!("/v1beta/models/{model}:generateContent"),
    )?;
    let mut parts = vec![json!({ "text": image_reference_prompt(request, references.len()) })];
    for (index, image) in references.iter().enumerate() {
        parts.push(json!({ "text": format!("{}:", image_reference_label(request, index)) }));
        parts.push(json!({
            "inlineData": {
                "mimeType": image.mime_type,
                "data": base64::engine::general_purpose::STANDARD.encode(&image.bytes)
            }
        }));
    }
    let mut generation_config = json!({ "responseModalities": ["TEXT", "IMAGE"] });
    let mut image_config = serde_json::Map::new();
    if let Some(size) = request.size.as_deref().and_then(gemini_aspect_ratio) {
        image_config.insert("aspectRatio".to_owned(), Value::String(size.to_owned()));
    }
    if let Some(quality) = request.quality.as_deref().and_then(gemini_image_size) {
        image_config.insert("imageSize".to_owned(), Value::String(quality.to_owned()));
    }
    if !image_config.is_empty() {
        generation_config["imageConfig"] = Value::Object(image_config);
    }
    let body = json!({
        "contents": [{ "role": "user", "parts": parts }],
        "generationConfig": generation_config
    });
    let value = send_json(gemini_auth_if_present(client.post(url), provider).json(&body)).await?;
    resolve_image_sources(client, parse_image_sources(&value)?).await
}

async fn call_imagen_image(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
) -> Result<Vec<GeneratedBlob>, String> {
    if !references.is_empty() {
        return Err("Imagen generation does not accept reference images".to_owned());
    }
    let url = agent::gemini_endpoint(
        &provider.profile.base_url,
        &format!("/v1beta/models/{model}:predict"),
    )?;
    let mut parameters = json!({ "sampleCount": request.count });
    if let Some(ratio) = request.size.as_deref().and_then(gemini_aspect_ratio) {
        parameters["aspectRatio"] = Value::String(ratio.to_owned());
    }
    let body = json!({
        "instances": [{ "prompt": effective_image_prompt(request) }],
        "parameters": parameters
    });
    let value = send_json(gemini_auth_if_present(client.post(url), provider).json(&body)).await?;
    resolve_image_sources(client, parse_image_sources(&value)?).await
}

fn parse_image_sources(value: &Value) -> Result<Vec<BlobSource>, String> {
    let mut sources = Vec::new();
    // Images API data entries are image outputs even when their URLs have no extension.
    if let Some(items) = value.get("data").and_then(Value::as_array) {
        for item in items {
            push_blob_source(&mut sources, item, None, true);
        }
    }
    collect_image_sources(value, &mut sources, 0, false);
    deduplicate_image_sources(&mut sources);
    if sources.is_empty() {
        return Err(provider_message(value)
            .unwrap_or_else(|| "The provider returned no image output".to_owned()));
    }
    Ok(sources)
}

fn collect_image_sources(
    value: &Value,
    sources: &mut Vec<BlobSource>,
    depth: usize,
    image_context: bool,
) {
    if depth > 12 {
        return;
    }
    match value {
        Value::Array(items) => {
            for item in items {
                collect_image_sources(item, sources, depth + 1, image_context);
            }
        }
        Value::Object(object) => {
            push_blob_source(sources, value, None, image_context);
            for (key, child) in object {
                let child_image_context = image_context
                    || matches!(
                        key.as_str(),
                        "image"
                            | "images"
                            | "imageData"
                            | "image_data"
                            | "image_url"
                            | "imageUrl"
                            | "inlineData"
                            | "inline_data"
                            | "generatedImage"
                            | "generated_image"
                    );
                if key == "content"
                    && let Some(content) = child.as_str()
                {
                    push_image_text_sources(sources, content, None);
                }
                collect_image_sources(child, sources, depth + 1, child_image_context);
            }
        }
        Value::String(text) if image_context => push_image_string_source(sources, text, None),
        _ => {}
    }
}

fn push_blob_source(
    sources: &mut Vec<BlobSource>,
    value: &Value,
    revised: Option<&str>,
    image_context: bool,
) {
    let Some(object) = value.as_object() else {
        return;
    };
    let type_is_image = object
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.to_ascii_lowercase().contains("image"));
    let mime_type = object
        .get("mime_type")
        .or_else(|| object.get("mimeType"))
        .or_else(|| object.get("content_type"))
        .or_else(|| object.get("contentType"))
        .and_then(Value::as_str);
    let has_image_mime =
        mime_type.is_some_and(|mime| mime.to_ascii_lowercase().starts_with("image/"));
    let source_is_image = image_context || type_is_image || has_image_mime;
    let base64 = object
        .get("b64_json")
        .or_else(|| object.get("base64"))
        .or_else(|| object.get("bytesBase64Encoded"))
        .or_else(|| object.get("bytes_base64_encoded"))
        .or_else(|| object.get("imageBase64"))
        .or_else(|| object.get("image_base64"))
        .or_else(|| object.get("data").filter(|_| source_is_image))
        .or_else(|| object.get("result").filter(|_| type_is_image))
        .and_then(Value::as_str);
    let url = object
        .get("url")
        .or_else(|| object.get("uri"))
        .and_then(Value::as_str)
        .filter(|value| source_is_image || looks_like_image_url(value));
    if base64.is_some() || url.is_some() {
        sources.push(BlobSource {
            base64: base64.map(str::to_owned),
            url: url.map(str::to_owned),
            mime_type: mime_type.map(str::to_owned),
            revised_prompt: object
                .get("revised_prompt")
                .or_else(|| object.get("revisedPrompt"))
                .and_then(Value::as_str)
                .or(revised)
                .map(str::to_owned),
        });
    }
}

fn push_image_text_sources(sources: &mut Vec<BlobSource>, text: &str, revised: Option<&str>) {
    let trimmed = text.trim();
    if trimmed.starts_with("data:image/")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
    {
        push_image_string_source(sources, trimmed, revised);
    }

    let mut cursor = 0;
    while let Some(start) = text[cursor..].find("![") {
        let start = cursor + start;
        let Some(open) = text[start..].find("](").map(|offset| start + offset + 2) else {
            break;
        };
        let Some(end) = text[open..].find(')').map(|offset| open + offset) else {
            break;
        };
        push_image_string_source(
            sources,
            text[open..end].trim().trim_matches(['<', '>']),
            revised,
        );
        cursor = end + 1;
    }

    let mut data_cursor = 0;
    while let Some(start) = text[data_cursor..].find("data:image/") {
        let start = data_cursor + start;
        let end = text[start..]
            .find(|character: char| {
                character.is_whitespace() || matches!(character, '"' | '\'' | ')' | ']')
            })
            .map(|offset| start + offset)
            .unwrap_or(text.len());
        push_image_string_source(sources, &text[start..end], revised);
        data_cursor = end;
    }
}

fn push_image_string_source(sources: &mut Vec<BlobSource>, value: &str, revised: Option<&str>) {
    let value = value.trim();
    if value.starts_with("data:image/")
        || value.starts_with("https://")
        || value.starts_with("http://")
    {
        sources.push(BlobSource {
            base64: None,
            url: Some(value.to_owned()),
            mime_type: parse_data_url(value).map(|(mime, _)| mime.to_owned()),
            revised_prompt: revised.map(str::to_owned),
        });
    }
}

fn looks_like_image_url(value: &str) -> bool {
    let value = value
        .split(['?', '#'])
        .next()
        .unwrap_or(value)
        .to_ascii_lowercase();
    value.starts_with("data:image/")
        || [".png", ".jpg", ".jpeg", ".webp", ".gif", ".avif"]
            .iter()
            .any(|extension| value.ends_with(extension))
}

fn deduplicate_image_sources(sources: &mut Vec<BlobSource>) {
    let mut seen = HashSet::new();
    sources.retain(|source| {
        let key = source
            .base64
            .as_deref()
            .map(|value| format!("base64:{value}"))
            .or_else(|| source.url.as_deref().map(|value| format!("url:{value}")));
        key.is_some_and(|key| seen.insert(key))
    });
}

async fn resolve_image_sources(
    client: &Client,
    sources: Vec<BlobSource>,
) -> Result<Vec<GeneratedBlob>, String> {
    let futures = sources.into_iter().map(|source| async move {
        let (bytes, declared_mime) =
            resolve_blob_source(client, source.base64, source.url, MAX_IMAGE_BYTES).await?;
        let mime_type = detect_image_mime(&bytes)
            .or_else(|| source.mime_type.filter(|mime| mime.starts_with("image/")))
            .or(declared_mime.filter(|mime| mime.starts_with("image/")))
            .ok_or_else(|| "The provider returned data that is not a supported image".to_owned())?;
        Ok::<_, String>(GeneratedBlob {
            bytes,
            mime_type,
            revised_prompt: source.revised_prompt,
        })
    });
    let results = join_all(futures).await;
    let mut blobs = Vec::new();
    let mut errors = Vec::new();
    for result in results {
        match result {
            Ok(blob) => blobs.push(blob),
            Err(error) => errors.push(error),
        }
    }
    if blobs.is_empty() {
        Err(errors.join("; "))
    } else {
        Ok(blobs)
    }
}

#[allow(clippy::too_many_arguments)]
async fn generate_audio(
    client: &Client,
    database: &Database,
    storage: &Path,
    selection: &MediaSelection,
    request: &MediaGenerationRequest,
    thread_id: Option<&str>,
    batch_id: String,
) -> Result<MediaBatchResult, String> {
    let calls = (0..request.count).map(|_| async {
        if selection.model.eq_ignore_ascii_case("grok-voice-tts") {
            grok_audio::call_grok_audio(client, &selection.provider, request).await
        } else if matches!(selection.protocol, ProviderProtocol::GeminiGenerateContent) {
            call_gemini_audio(client, &selection.provider, &selection.model, request).await
        } else {
            call_openai_audio(client, &selection.provider, &selection.model, request).await
        }
    });
    let results = join_all(calls).await;
    let mut assets = Vec::new();
    let mut errors = Vec::new();
    for result in results {
        match result {
            Ok(blob) => match save_completed_blob(
                database, storage, selection, request, thread_id, &batch_id, blob,
            )
            .await
            {
                Ok(asset) => assets.push(asset),
                Err(error) => errors.push(error),
            },
            Err(error) => errors.push(error),
        }
    }
    if assets.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(MediaBatchResult {
        batch_id,
        assets,
        errors,
    })
}

async fn call_openai_audio(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    request: &MediaGenerationRequest,
) -> Result<GeneratedBlob, String> {
    let url = agent::endpoint(&provider.profile.base_url, "/v1/audio/speech")?;
    let requested_format = request
        .output_format
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("mp3")
        .to_ascii_lowercase();
    let mut body = json!({
        "model": model,
        "input": request.prompt.trim(),
        "voice": request.voice.as_deref().unwrap_or("alloy"),
        "response_format": requested_format
    });
    insert_optional_string(&mut body, "instructions", request.instructions.as_deref());
    let response = bearer_auth_if_present(client.post(url), provider)
        .json(&body)
        .send()
        .await
        .map_err(|error| format!("Audio provider connection failed: {error}"))?;
    let status = response.status();
    let mime = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(clean_content_type);
    if !status.is_success() {
        return Err(response_error(response, MAX_JSON_BYTES).await);
    }
    let mut bytes = read_limited_response(response, MAX_AUDIO_BYTES).await?;
    let mut mime_type = mime.unwrap_or_else(|| audio_mime_for_format(&requested_format).to_owned());
    if requested_format == "pcm" || mime_type.to_ascii_lowercase().contains("l16") {
        bytes = pcm16_to_wav(&bytes, 24_000, 1);
        mime_type = "audio/wav".to_owned();
    }
    Ok(GeneratedBlob {
        bytes,
        mime_type,
        revised_prompt: None,
    })
}

async fn call_gemini_audio(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    request: &MediaGenerationRequest,
) -> Result<GeneratedBlob, String> {
    let model = validate_model_segment(model)?;
    let url = agent::gemini_endpoint(
        &provider.profile.base_url,
        &format!("/v1beta/models/{model}:generateContent"),
    )?;
    let voice = request.voice.as_deref().unwrap_or("Kore");
    let prompt = match request.instructions.as_deref().map(str::trim) {
        Some(instructions) if !instructions.is_empty() => {
            format!("{instructions}\n\n{}", request.prompt.trim())
        }
        _ => request.prompt.trim().to_owned(),
    };
    let body = json!({
        "contents": [{ "role": "user", "parts": [{ "text": prompt }] }],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {
                "voiceConfig": {
                    "prebuiltVoiceConfig": { "voiceName": voice }
                }
            }
        }
    });
    let value = send_json(gemini_auth_if_present(client.post(url), provider).json(&body)).await?;
    let inline = value
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("content"))
        .and_then(|item| item.get("parts"))
        .and_then(Value::as_array)
        .and_then(|parts| {
            parts
                .iter()
                .find_map(|part| part.get("inlineData").or_else(|| part.get("inline_data")))
        })
        .ok_or_else(|| {
            provider_message(&value)
                .unwrap_or_else(|| "The Gemini provider returned no audio output".to_owned())
        })?;
    let encoded = inline
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "The Gemini audio output has no data".to_owned())?;
    let mut bytes = decode_base64_limited(encoded, MAX_AUDIO_BYTES)?;
    let mut mime_type = inline
        .get("mimeType")
        .or_else(|| inline.get("mime_type"))
        .and_then(Value::as_str)
        .map(clean_content_type)
        .unwrap_or_else(|| "audio/L16".to_owned());
    if mime_type.to_ascii_lowercase().contains("l16")
        || mime_type.to_ascii_lowercase().contains("pcm")
    {
        bytes = pcm16_to_wav(&bytes, 24_000, 1);
        mime_type = "audio/wav".to_owned();
    }
    Ok(GeneratedBlob {
        bytes,
        mime_type,
        revised_prompt: None,
    })
}

async fn generate_videos(
    database: &Database,
    client: &Client,
    selection: &MediaSelection,
    request: &MediaGenerationRequest,
    thread_id: Option<&str>,
    references: &[ManagedReference],
    batch_id: String,
) -> Result<MediaBatchResult, String> {
    let mut published_request = request.clone();
    let needs_upload = !references.is_empty()
        && (is_seedance_video_model(&selection.model)
            || (is_minimax_video_model(&selection.model)
                && !uses_direct_minimax_media(&selection.provider)));
    let references = if needs_upload {
        let urls =
            upload_video_references(client, &selection.provider, &selection.model, references)
                .await?;
        published_request.reference_urls.clear();
        published_request.reference_video_urls.clear();
        published_request.reference_audio_urls.clear();
        for (reference, url) in references.iter().zip(urls) {
            match reference.kind {
                AttachmentKind::Image => published_request.reference_urls.push(url),
                AttachmentKind::Video => published_request.reference_video_urls.push(url),
                AttachmentKind::Audio => published_request.reference_audio_urls.push(url),
                _ => return Err("Unsupported media reference".to_owned()),
            }
        }
        published_request.reference_attachment_ids.clear();
        &[][..]
    } else {
        references
    };
    let request = &published_request;
    let calls = (0..request.count).map(|_| async {
        if matches!(selection.protocol, ProviderProtocol::GeminiGenerateContent)
            && is_gemini_video_model(&selection.model)
        {
            create_gemini_video(client, &selection.provider, &selection.model, request).await
        } else if is_minimax_video_model(&selection.model)
            || is_seedance_video_model(&selection.model)
        {
            create_native_video(
                client,
                &selection.provider,
                &selection.model,
                request,
                references,
            )
            .await
        } else if is_grok_video_model(&selection.model) {
            create_grok_video(
                client,
                &selection.provider,
                &selection.model,
                request,
                references,
            )
            .await
        } else {
            create_openai_video(client, &selection.provider, &selection.model, request).await
        }
    });
    let results = join_all(calls).await;
    let now = now_millis();
    let mut assets = Vec::new();
    let mut errors = Vec::new();
    for result in results {
        match result {
            Ok(job) => {
                let asset = MediaAsset {
                    id: uuid::Uuid::new_v4().simple().to_string(),
                    batch_id: batch_id.clone(),
                    thread_id: thread_id.map(str::to_owned),
                    provider_id: selection.provider.profile.id.clone(),
                    provider_name: selection.provider.profile.name.clone(),
                    kind: MediaKind::Video,
                    status: if job.output.is_some() {
                        MediaStatus::InProgress
                    } else {
                        job.status.clone()
                    },
                    video_output: job.output,
                    gateway_status: job.gateway_status,
                    download_progress: (job.status == MediaStatus::Completed).then_some(
                        MediaDownloadProgress {
                            received_bytes: 0,
                            total_bytes: None,
                        },
                    ),
                    prompt: request.prompt.trim().to_owned(),
                    model: selection.model.clone(),
                    mime_type: None,
                    file_name: None,
                    file_path: None,
                    remote_id: Some(job.id),
                    revised_prompt: None,
                    error: None,
                    progress: job.progress,
                    size: video_size_label(request),
                    quality: request.quality.clone(),
                    output_format: Some("mp4".to_owned()),
                    background: None,
                    count: request.count,
                    voice: None,
                    seconds: request.seconds,
                    created_at: now,
                    updated_at: now,
                };
                database.save_media_asset(&asset)?;
                assets.push(asset);
            }
            Err(error) => errors.push(error),
        }
    }
    if assets.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(MediaBatchResult {
        batch_id,
        assets,
        errors,
    })
}

async fn create_openai_video(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    request: &MediaGenerationRequest,
) -> Result<RemoteVideoJob, String> {
    let url = agent::endpoint(&provider.profile.base_url, "/v1/videos")?;
    let mut form = Form::new()
        .text("model", model.to_owned())
        .text("prompt", request.prompt.trim().to_owned());
    if let Some(size) = request
        .size
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        form = form.text("size", size.to_owned());
    }
    if let Some(seconds) = request.seconds {
        form = form.text("seconds", seconds.to_string());
    }
    let value =
        send_json(bearer_auth_if_present(client.post(url), provider).multipart(form)).await?;
    compatible_video_job(&value)
}

async fn create_grok_video(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
) -> Result<RemoteVideoJob, String> {
    let (path, body) = grok_video_request(model, request, references)?;
    let url = agent::endpoint(&provider.profile.base_url, path)?;
    let value = send_json(bearer_auth_if_present(client.post(url), provider).json(&body)).await?;
    compatible_video_job(&value)
}

fn grok_video_request(
    model: &str,
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
) -> Result<(&'static str, Value), String> {
    let path = if request.video_mode == VideoGenerationMode::Video {
        "/v1/videos/edits"
    } else {
        "/v1/videos/generations"
    };
    let mut body = json!({
        "model": model,
        "prompt": numbered_reference_prompt(request.prompt.trim(), if request.video_mode == VideoGenerationMode::Video { 0 } else { references.len() }, false),
    });
    match request.video_mode {
        VideoGenerationMode::Text => {}
        VideoGenerationMode::FirstLast => {
            return Err("Grok does not support first/last frames".to_owned());
        }
        VideoGenerationMode::Image => {
            let reference = references
                .first()
                .ok_or_else(|| "Image-to-video requires one source image".to_owned())?;
            body["image"] = json!({ "url": reference_data_url(reference) });
        }
        VideoGenerationMode::Reference => {
            body["reference_images"] = Value::Array(
                references
                    .iter()
                    .map(|reference| json!({ "url": reference_data_url(reference) }))
                    .collect(),
            );
        }
        VideoGenerationMode::Video => {
            let reference = references
                .first()
                .ok_or_else(|| "Video editing requires one MP4 source video".to_owned())?;
            body["video"] = json!({ "url": reference_data_url(reference) });
        }
    }
    if request.video_mode != VideoGenerationMode::Video {
        if let Some(aspect_ratio) = request
            .video_aspect_ratio
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| grok_video_aspect_ratio(request.size.as_deref()))
        {
            body["aspect_ratio"] = Value::String(aspect_ratio.to_owned());
        }
        if let Some(resolution) = request
            .video_resolution
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| grok_video_resolution(request.size.as_deref()))
        {
            body["resolution"] = Value::String(resolution.to_ascii_lowercase());
        }
        if let Some(seconds) = request.seconds {
            body["duration"] = Value::from(seconds);
        }
    }
    Ok((path, body))
}

fn reference_data_url(reference: &ManagedReference) -> String {
    format!(
        "data:{};base64,{}",
        reference.mime_type,
        base64::engine::general_purpose::STANDARD.encode(&reference.bytes)
    )
}

async fn create_gemini_video(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    request: &MediaGenerationRequest,
) -> Result<RemoteVideoJob, String> {
    let model = validate_model_segment(model)?;
    let url = agent::gemini_endpoint(
        &provider.profile.base_url,
        &format!("/v1beta/models/{model}:predictLongRunning"),
    )?;
    let mut parameters = serde_json::Map::new();
    parameters.insert("sampleCount".to_owned(), Value::from(1));
    if let Some(ratio) = request.size.as_deref().and_then(gemini_video_aspect_ratio) {
        parameters.insert("aspectRatio".to_owned(), Value::String(ratio.to_owned()));
    }
    if let Some(seconds) = request.seconds {
        parameters.insert("durationSeconds".to_owned(), Value::from(seconds));
    }
    let body = json!({
        "instances": [{ "prompt": request.prompt.trim() }],
        "parameters": parameters
    });
    let value = send_json(gemini_auth_if_present(client.post(url), provider).json(&body)).await?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "The Gemini video provider returned no operation name".to_owned())?;
    Ok(RemoteVideoJob {
        id: name.to_owned(),
        status: MediaStatus::Queued,
        progress: None,
        output: None,
        gateway_status: None,
    })
}

fn compatible_video_job(value: &Value) -> Result<RemoteVideoJob, String> {
    let task = video_task_payload(value);
    let id = ["task_id", "id", "request_id", "requestId"]
        .iter()
        .find_map(|key| {
            task.get(key)
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
        })
        .ok_or_else(|| "The video provider returned no task ID".to_owned())?;
    validate_remote_id(id)?;
    let status = checked_video_status(task, true)?;
    if status == MediaStatus::Failed {
        return Err(provider_message(task).unwrap_or_else(|| "Video generation failed".to_owned()));
    }
    let output = (status == MediaStatus::Completed).then(|| compatible_video_output(task));
    Ok(RemoteVideoJob {
        id: id.to_owned(),
        status,
        progress: parse_progress(task),
        output,
        gateway_status: task
            .get("gateway_status")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

fn checked_video_status(task: &Value, submission: bool) -> Result<MediaStatus, String> {
    let raw = task
        .get("status")
        .or_else(|| task.get("state"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if matches!(
        raw.as_str(),
        "submission_unknown" | "reconciliation_required"
    ) {
        let message = provider_message(task).unwrap_or_else(|| {
            "Video submission needs reconciliation. Contact support before retrying.".to_owned()
        });
        let task_id = ["task_id", "id", "request_id", "requestId"]
            .iter()
            .find_map(|key| {
                task.get(key)
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
            });
        return Err(match task_id {
            Some(id) => format!("{message} (gateway task ID: {id})"),
            None => message,
        });
    }
    if !(matches!(
        raw.as_str(),
        "queued"
            | "pending"
            | "submitted"
            | "submitting"
            | "in_progress"
            | "processing"
            | "running"
            | "billing"
            | "completed"
            | "succeeded"
            | "success"
            | "done"
            | "failed"
            | "error"
            | "cancelled"
            | "canceled"
            | "expired"
    ) || submission && raw.is_empty())
    {
        return Err(format!(
            "Video provider returned a missing or unknown task status: {raw}"
        ));
    }
    Ok(parse_video_status(Some(&raw)))
}

fn compatible_video_output(task: &Value) -> MediaVideoOutput {
    let url = [
        "/content/url",
        "/video/url",
        "/url",
        "/video_url",
        "/download_url",
    ]
    .iter()
    .find_map(|path| task.pointer(path).and_then(Value::as_str))
    .map(str::to_owned);
    MediaVideoOutput::Compatible { url }
}

fn video_status_request(request: RequestBuilder) -> RequestBuilder {
    request
        .timeout(VIDEO_STATUS_TIMEOUT)
        .header("Cache-Control", "no-cache, no-store, max-age=0")
        .header("Pragma", "no-cache")
}

async fn poll_openai_video(
    client: &Client,
    provider: &MediaProvider,
    remote_id: &str,
    canonical_v1: bool,
) -> Result<VideoPoll, String> {
    validate_remote_id(remote_id)?;
    let endpoint = if canonical_v1 {
        native_endpoint
    } else {
        agent::endpoint
    };
    let url = endpoint(
        &provider.profile.base_url,
        &format!("/v1/videos/{remote_id}"),
    )?;
    let value = send_json(bearer_auth_if_present(
        video_status_request(client.get(url)),
        provider,
    ))
    .await?;
    let task = video_task_payload(&value);
    let status = checked_video_status(task, false)?;
    if status == MediaStatus::Failed {
        return Ok(VideoPoll::Failed {
            error: provider_message(task)
                .unwrap_or_else(|| "Video generation failed at the provider".to_owned()),
        });
    }
    if status != MediaStatus::Completed {
        return Ok(VideoPoll::Pending {
            status,
            progress: parse_progress(task),
            gateway_status: task
                .get("gateway_status")
                .and_then(Value::as_str)
                .map(str::to_owned),
            error: task
                .get("error")
                .filter(|value| !value.is_null())
                .or_else(|| task.get("error_message"))
                .and_then(|_| provider_message(task)),
        });
    }
    Ok(VideoPoll::Ready(compatible_video_output(task)))
}

async fn poll_gemini_video(
    client: &Client,
    provider: &MediaProvider,
    remote_id: &str,
) -> Result<VideoPoll, String> {
    validate_gemini_operation(remote_id)?;
    let operation_path = if remote_id.starts_with("v1beta/") {
        format!("/{remote_id}")
    } else {
        format!("/v1beta/{}", remote_id.trim_start_matches('/'))
    };
    let url = agent::gemini_endpoint(&provider.profile.base_url, &operation_path)?;
    let value = send_json(gemini_auth_if_present(
        video_status_request(client.get(url)),
        provider,
    ))
    .await?;
    if value.get("done").and_then(Value::as_bool) != Some(true) {
        return Ok(VideoPoll::Pending {
            status: MediaStatus::InProgress,
            progress: parse_progress(&value),
            gateway_status: None,
            error: None,
        });
    }
    if let Some(error) = value.get("error") {
        return Ok(VideoPoll::Failed {
            error: provider_message(error)
                .unwrap_or_else(|| "Gemini video generation failed".to_owned()),
        });
    }
    let video_uri = find_string_by_keys(&value, &["uri", "videoUri", "video_uri"])
        .filter(|uri| uri.starts_with("https://") || uri.starts_with("http://"))
        .ok_or_else(|| {
            "Gemini completed the video job without a downloadable video URI".to_owned()
        })?;
    Ok(VideoPoll::Ready(MediaVideoOutput::Gemini {
        url: video_uri.to_owned(),
    }))
}

async fn download_video_output(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    id: &str,
    output: &MediaVideoOutput,
    on_progress: &(dyn Fn(MediaDownloadProgress) + Send + Sync),
) -> Result<VideoPoll, String> {
    let content_path = format!("/v1/videos/{id}/content");
    let download_request =
        |request: RequestBuilder| request.timeout(std::time::Duration::from_secs(30 * 60));
    let response = match output {
        MediaVideoOutput::Compatible { url } => {
            let endpoint = if is_minimax_video_model(model)
                || is_seedance_video_model(model)
                || id.starts_with("media_")
            {
                native_endpoint
            } else {
                agent::endpoint
            };
            // Prefer returned CDN bytes; a relay may spend minutes copying its
            // content endpoint. Output URLs never receive API credentials.
            if let Some(url) = url
                .as_ref()
                .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
            {
                let parsed =
                    reqwest::Url::parse(url).map_err(|_| "Invalid video output URL".to_owned())?;
                if !parsed.username().is_empty() || parsed.password().is_some() {
                    return Err("Video output URL contains credentials".to_owned());
                }
                match tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    download_request(client.get(parsed)).send(),
                )
                .await
                {
                    Ok(Ok(response)) if response.status().is_success() => {
                        if let Ok(completed) = download_video_response(response, on_progress).await
                        {
                            return Ok(completed);
                        }
                    }
                    _ => {}
                }
            }
            let url = endpoint(&provider.profile.base_url, &content_path)?;
            download_request(bearer_auth_if_present(client.get(url), provider))
        }
        MediaVideoOutput::MiniMax { url } => {
            if url == &content_path {
                download_request(bearer_auth_if_present(
                    client.get(native_endpoint(&provider.profile.base_url, url)?),
                    provider,
                ))
            } else {
                let parsed = reqwest::Url::parse(url)
                    .map_err(|_| "Invalid MiniMax output URL".to_owned())?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                {
                    return Err("Invalid MiniMax output URL".to_owned());
                }
                download_request(client.get(parsed))
            }
        }
        MediaVideoOutput::Gemini { url } => {
            download_request(gemini_auth_if_present(client.get(url), provider))
        }
    };
    on_progress(MediaDownloadProgress {
        received_bytes: 0,
        total_bytes: None,
    });
    let response = tokio::time::timeout(std::time::Duration::from_secs(30), response.send())
        .await
        .map_err(|_| {
            "Video generated, but the download did not respond within 30 seconds".to_owned()
        })?
        .map_err(|error| format!("Video download failed: {error}"))?;
    download_video_response(response, on_progress).await
}

async fn download_video_response(
    response: Response,
    on_progress: &(dyn Fn(MediaDownloadProgress) + Send + Sync),
) -> Result<VideoPoll, String> {
    let status = response.status();
    let mime_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(clean_content_type)
        .filter(|value| value.starts_with("video/"))
        .unwrap_or_else(|| "video/mp4".to_owned());
    if !status.is_success() {
        return Err(response_error(response, MAX_JSON_BYTES).await);
    }
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if content_type.contains("text/html") || content_type.contains("application/json") {
        return Err("The video URL returned a document instead of video bytes".to_owned());
    }
    let total_bytes = response.content_length();
    if total_bytes.is_some_and(|length| length > MAX_VIDEO_BYTES as u64) {
        return Err("Video exceeds the 1024 MiB limit".to_owned());
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    let mut reported = std::time::Instant::now();
    while let Some(chunk) = tokio::time::timeout(std::time::Duration::from_secs(30), stream.next())
        .await
        .map_err(|_| {
            "Video generated, but the download stalled for 30 seconds; retry retrieval".to_owned()
        })?
    {
        let chunk = chunk.map_err(|error| format!("Could not read video: {error}"))?;
        if bytes.len().saturating_add(chunk.len()) > MAX_VIDEO_BYTES {
            return Err("Video exceeds the 1024 MiB limit".to_owned());
        }
        let first = bytes.is_empty();
        bytes.extend_from_slice(&chunk);
        if first || reported.elapsed() >= std::time::Duration::from_millis(250) {
            on_progress(MediaDownloadProgress {
                received_bytes: bytes.len() as u64,
                total_bytes,
            });
            reported = std::time::Instant::now();
        }
    }
    if bytes.is_empty() {
        return Err("The provider returned an empty video".to_owned());
    }
    Ok(VideoPoll::Completed { bytes, mime_type })
}

async fn save_completed_blob(
    database: &Database,
    storage: &Path,
    selection: &MediaSelection,
    request: &MediaGenerationRequest,
    thread_id: Option<&str>,
    batch_id: &str,
    blob: GeneratedBlob,
) -> Result<MediaAsset, String> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let extension = extension_for_mime(&blob.mime_type, request.kind.clone());
    let file_name = format!("{id}.{extension}");
    let path = write_media_file(storage, &file_name, &blob.bytes).await?;
    let now = now_millis();
    let asset = MediaAsset {
        id,
        batch_id: batch_id.to_owned(),
        thread_id: thread_id.map(str::to_owned),
        provider_id: selection.provider.profile.id.clone(),
        provider_name: selection.provider.profile.name.clone(),
        kind: request.kind.clone(),
        status: MediaStatus::Completed,
        prompt: request.prompt.trim().to_owned(),
        model: selection.model.clone(),
        mime_type: Some(blob.mime_type),
        file_name: Some(file_name),
        file_path: Some(path.to_string_lossy().into_owned()),
        remote_id: None,
        video_output: None,
        gateway_status: None,
        download_progress: None,
        revised_prompt: blob.revised_prompt,
        error: None,
        progress: Some(100),
        size: request.size.clone(),
        quality: request.quality.clone(),
        output_format: request.output_format.clone(),
        background: request.background.clone(),
        count: request.count,
        voice: request.voice.clone(),
        seconds: request.seconds,
        created_at: now,
        updated_at: now,
    };
    if let Err(error) = database.save_media_asset(&asset) {
        let _ = tokio::fs::remove_file(path).await;
        return Err(error);
    }
    Ok(asset)
}

pub fn failed_asset(
    database: &Database,
    request: &MediaGenerationRequest,
    thread_id: Option<&str>,
    provider_id: &str,
    provider_name: &str,
    model: &str,
    error: &str,
) -> Result<MediaBatchResult, String> {
    let now = now_millis();
    let batch_id = uuid::Uuid::new_v4().simple().to_string();
    let asset = MediaAsset {
        id: uuid::Uuid::new_v4().simple().to_string(),
        batch_id: batch_id.clone(),
        thread_id: thread_id.map(str::to_owned),
        provider_id: provider_id.to_owned(),
        provider_name: provider_name.to_owned(),
        kind: request.kind.clone(),
        status: MediaStatus::Failed,
        prompt: request.prompt.trim().to_owned(),
        model: model.to_owned(),
        mime_type: None,
        file_name: None,
        file_path: None,
        remote_id: None,
        video_output: None,
        gateway_status: None,
        download_progress: None,
        revised_prompt: None,
        error: Some(error.to_owned()),
        progress: None,
        size: request.size.clone(),
        quality: request.quality.clone(),
        output_format: request.output_format.clone(),
        background: request.background.clone(),
        count: request.count,
        voice: request.voice.clone(),
        seconds: request.seconds,
        created_at: now,
        updated_at: now,
    };
    database.save_media_asset(&asset)?;
    Ok(MediaBatchResult {
        batch_id,
        assets: vec![asset],
        errors: vec![error.to_owned()],
    })
}

async fn write_media_file(
    storage: &Path,
    file_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    let destination = safe_media_path(storage, file_name)?;
    tokio::fs::create_dir_all(storage)
        .await
        .map_err(|error| format!("Could not create media storage: {error}"))?;
    crate::filesystem::restrict_directory(storage)?;
    let temporary = storage.join(format!(".{file_name}.tmp"));
    let mut file = tokio::fs::File::create(&temporary)
        .await
        .map_err(|error| format!("Could not stage media output: {error}"))?;
    crate::filesystem::restrict_file(&temporary)?;
    if let Err(error) = file.write_all(bytes).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(format!("Could not write media output: {error}"));
    }
    if let Err(error) = file.sync_all().await {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(format!("Could not finalize media output: {error}"));
    }
    drop(file);
    if let Err(error) = tokio::fs::rename(&temporary, &destination).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(format!("Could not activate media output: {error}"));
    }
    crate::filesystem::restrict_file(&destination)?;
    Ok(destination)
}

fn enrich_asset(storage: &Path, mut asset: MediaAsset) -> Result<MediaAsset, String> {
    if asset.status == MediaStatus::InProgress
        && asset.video_output.is_some()
        && asset.download_progress.is_none()
    {
        asset.download_progress = Some(MediaDownloadProgress {
            received_bytes: 0,
            total_bytes: None,
        });
    }

    asset.file_path = match asset.file_name.as_deref() {
        Some(file_name) => {
            let path = safe_media_path(storage, file_name)?;
            path.is_file().then(|| path.to_string_lossy().into_owned())
        }
        None => None,
    };
    if asset.status == MediaStatus::Completed
        && asset.file_name.is_some()
        && asset.file_path.is_none()
    {
        asset.status = MediaStatus::Failed;
        asset.error = Some("The generated media file is missing".to_owned());
    }
    Ok(asset)
}

fn safe_media_path(storage: &Path, file_name: &str) -> Result<PathBuf, String> {
    if file_name.is_empty()
        || file_name.len() > 200
        || !file_name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
        || file_name.starts_with('.')
        || file_name.contains("..")
    {
        return Err("Stored media file name is invalid".to_owned());
    }
    Ok(storage.join(file_name))
}

async fn send_json(builder: reqwest::RequestBuilder) -> Result<Value, String> {
    let response = builder
        .send()
        .await
        .map_err(|error| format!("Media provider connection failed: {error}"))?;
    let status = response.status();
    let response_path = response.url().path().to_owned();
    let is_html = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/html"));
    let bytes = read_limited_response(response, MAX_JSON_BYTES).await?;
    if is_html || bytes.starts_with(b"<!doctype html") || bytes.starts_with(b"<!DOCTYPE html") {
        return Err(format!(
            "Media endpoint {response_path} returned an HTML page ({status}) instead of JSON. Check the connection Base URL and gateway media routes."
        ));
    }
    if !status.is_success() {
        return Err(format!(
            "Media provider request failed ({status}): {}",
            provider_error_detail(&bytes)
        ));
    }
    let value: Value = if bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&bytes).map_err(|_| {
            format!(
                "Media provider returned invalid JSON ({status}): {}",
                clean_error_text(&String::from_utf8_lossy(&bytes))
            )
        })?
    };
    Ok(value)
}

async fn response_error(response: Response, maximum: usize) -> String {
    let status = response.status();
    match read_limited_response(response, maximum).await {
        Ok(bytes) => {
            let detail = provider_error_detail(&bytes);
            format!("Media provider request failed ({status}): {detail}")
        }
        Err(error) => format!("Media provider request failed ({status}): {error}"),
    }
}

fn provider_error_detail(bytes: &[u8]) -> String {
    serde_json::Deserializer::from_slice(bytes)
        .into_iter::<Value>()
        .next()
        .and_then(Result::ok)
        .as_ref()
        .and_then(provider_message)
        .unwrap_or_else(|| {
            let text = clean_error_text(&String::from_utf8_lossy(bytes));
            if text.is_empty() {
                "Unknown provider error".to_owned()
            } else {
                text
            }
        })
}

async fn read_limited_response(response: Response, maximum: usize) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > maximum as u64)
    {
        return Err(format!(
            "Provider response exceeds the {} MiB limit",
            maximum / 1024 / 1024
        ));
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| format!("Could not read provider response: {error}"))?;
        if bytes.len().saturating_add(chunk.len()) > maximum {
            return Err(format!(
                "Provider response exceeds the {} MiB limit",
                maximum / 1024 / 1024
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn resolve_blob_source(
    client: &Client,
    encoded: Option<String>,
    url: Option<String>,
    maximum: usize,
) -> Result<(Vec<u8>, Option<String>), String> {
    if let Some(encoded) = encoded {
        return Ok((decode_base64_limited(&encoded, maximum)?, None));
    }
    let url = url.ok_or_else(|| "Media output has neither data nor a URL".to_owned())?;
    if let Some((mime, encoded)) = parse_data_url(&url) {
        return Ok((
            decode_base64_limited(encoded, maximum)?,
            Some(mime.to_owned()),
        ));
    }
    let parsed = reqwest::Url::parse(&url)
        .map_err(|_| "Provider returned an invalid media URL".to_owned())?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err("Provider returned a media URL with an unsupported scheme".to_owned());
    }
    let response = client
        .get(parsed)
        .send()
        .await
        .map_err(|error| format!("Could not download generated media: {error}"))?;
    let status = response.status();
    let mime = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(clean_content_type);
    if !status.is_success() {
        return Err(response_error(response, MAX_JSON_BYTES).await);
    }
    Ok((read_limited_response(response, maximum).await?, mime))
}

fn parse_data_url(value: &str) -> Option<(&str, &str)> {
    let rest = value.strip_prefix("data:")?;
    let (metadata, data) = rest.split_once(',')?;
    let mime = metadata.strip_suffix(";base64")?;
    Some((mime, data))
}

fn decode_base64_limited(value: &str, maximum: usize) -> Result<Vec<u8>, String> {
    if value.len() > maximum.saturating_mul(4) / 3 + 16 {
        return Err("Base64 media output exceeds the size limit".to_owned());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value.trim())
        .map_err(|_| "Provider returned invalid base64 media data".to_owned())?;
    if bytes.is_empty() || bytes.len() > maximum {
        return Err("Decoded media output is empty or exceeds the size limit".to_owned());
    }
    Ok(bytes)
}

fn detect_image_mime(bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png".to_owned())
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg".to_owned())
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp".to_owned())
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif".to_owned())
    } else {
        None
    }
}

fn extension_for_mime(mime: &str, kind: MediaKind) -> &'static str {
    let mime = clean_content_type(mime).to_ascii_lowercase();
    match mime.as_str() {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/png" => "png",
        "audio/wav" | "audio/wave" | "audio/x-wav" => "wav",
        "audio/aac" => "aac",
        "audio/flac" => "flac",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "video/mp4" => "mp4",
        _ => match kind {
            MediaKind::Image => "png",
            MediaKind::Audio => "mp3",
            MediaKind::Video => "mp4",
        },
    }
}

fn audio_mime_for_format(format: &str) -> &'static str {
    match format {
        "wav" | "pcm" => "audio/wav",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "opus" => "audio/ogg",
        _ => "audio/mpeg",
    }
}

fn pcm16_to_wav(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_len = pcm.len().min(u32::MAX as usize - 36) as u32;
    let byte_rate = sample_rate
        .saturating_mul(u32::from(channels))
        .saturating_mul(2);
    let block_align = channels.saturating_mul(2);
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36_u32.saturating_add(data_len)).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&pcm[..data_len as usize]);
    wav
}

fn insert_optional_string(object: &mut Value, key: &str, value: Option<&str>) {
    if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
        object[key] = Value::String(value.to_owned());
    }
}

fn provider_message(value: &Value) -> Option<String> {
    let candidates = [
        value.pointer("/error/message"),
        value.pointer("/error/status"),
        value.get("error_message"),
        value.get("error"),
        value.get("message"),
        value.get("detail"),
    ];
    candidates
        .into_iter()
        .flatten()
        .find_map(Value::as_str)
        .map(clean_error_text)
        .filter(|value| !value.is_empty())
}

fn clean_error_text(value: &str) -> String {
    let mut output = String::new();
    let mut inside_tag = false;
    for character in value.chars().take(2_000) {
        match character {
            '<' => inside_tag = true,
            '>' => inside_tag = false,
            _ if !inside_tag => output.push(character),
            _ => {}
        }
    }
    output.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_content_type(value: &str) -> String {
    value
        .split(';')
        .next()
        .unwrap_or(value)
        .trim()
        .to_ascii_lowercase()
}

fn parse_video_status(status: Option<&str>) -> MediaStatus {
    match status
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "completed" | "succeeded" | "success" | "done" => MediaStatus::Completed,
        "failed" | "error" | "cancelled" | "canceled" | "expired" => MediaStatus::Failed,
        "in_progress" | "processing" | "running" | "billing" => MediaStatus::InProgress,
        _ => MediaStatus::Queued,
    }
}

fn video_task_payload(value: &Value) -> &Value {
    fn unwrap(value: &Value, depth: usize, allow_id: bool) -> Option<&Value> {
        if depth < 3 {
            for key in ["task", "data", "video"] {
                if let Some(child) = value.get(key).filter(|item| item.is_object())
                    && let Some(task) = unwrap(child, depth + 1, key != "video")
                {
                    return Some(task);
                }
            }
        }
        (value
            .get("status")
            .or_else(|| value.get("state"))
            .is_some_and(Value::is_string)
            || (allow_id
                && ["task_id", "id", "request_id", "requestId"]
                    .iter()
                    .any(|key| {
                        value
                            .get(key)
                            .and_then(Value::as_str)
                            .is_some_and(|id| !id.trim().is_empty())
                    })))
        .then_some(value)
    }
    unwrap(value, 0, true).unwrap_or(value)
}

fn parse_progress(value: &Value) -> Option<u32> {
    [
        value.get("progress"),
        value.pointer("/metadata/progressPercentage"),
        value.pointer("/metadata/progress_percent"),
    ]
    .into_iter()
    .flatten()
    .find_map(|item| {
        item.as_f64()
            .filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
    })
    .map(|value| value.round() as u32)
}

fn find_string_by_keys<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    match value {
        Value::Object(object) => {
            for key in keys {
                if let Some(result) = object.get(*key).and_then(Value::as_str) {
                    return Some(result);
                }
            }
            object
                .values()
                .find_map(|item| find_string_by_keys(item, keys))
        }
        Value::Array(items) => items
            .iter()
            .find_map(|item| find_string_by_keys(item, keys)),
        _ => None,
    }
}

fn validate_model_segment(model: &str) -> Result<&str, String> {
    let model = model.trim().trim_start_matches("models/");
    if model.is_empty()
        || !model.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
    {
        return Err("Media model name is invalid".to_owned());
    }
    Ok(model)
}

fn validate_remote_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 240
        || !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err("Video job ID is invalid".to_owned());
    }
    Ok(())
}

fn validate_gemini_operation(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 500
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | '/')
        })
        || value.contains("..")
    {
        return Err("Gemini video operation name is invalid".to_owned());
    }
    Ok(())
}

fn is_gemini_video_model(model: &str) -> bool {
    model
        .trim_start_matches("models/")
        .to_ascii_lowercase()
        .starts_with("veo")
}

fn is_imagen_model(model: &str) -> bool {
    model
        .trim_start_matches("models/")
        .to_ascii_lowercase()
        .starts_with("imagen-")
}

fn is_grok_video_model(model: &str) -> bool {
    model
        .trim_start_matches("models/")
        .to_ascii_lowercase()
        .starts_with("grok-imagine-video")
}

fn is_grok_image_model(model: &str) -> bool {
    let model = model.trim_start_matches("models/").to_ascii_lowercase();
    (model == "grok-imagine" || model.starts_with("grok-imagine-")) && !is_grok_video_model(&model)
}

fn insert_grok_image_options(body: &mut Value, request: &MediaGenerationRequest) {
    if let Some(aspect_ratio) = request.size.as_deref().and_then(grok_image_aspect_ratio) {
        body["aspect_ratio"] = Value::String(aspect_ratio.to_owned());
    }
    if let Some(resolution) =
        grok_image_resolution(request.size.as_deref(), request.quality.as_deref())
    {
        body["resolution"] = Value::String(resolution.to_owned());
    }
}

fn grok_image_aspect_ratio(size: &str) -> Option<&'static str> {
    match size.trim().to_ascii_lowercase().as_str() {
        "1024x1024" | "2048x2048" | "1:1" | "square" => Some("1:1"),
        "1536x1024" | "3:2" | "landscape" => Some("3:2"),
        "1024x1536" | "2:3" | "portrait" => Some("2:3"),
        "2048x1152" | "3840x2160" | "16:9" => Some("16:9"),
        "1152x2048" | "2160x3840" | "9:16" => Some("9:16"),
        _ => None,
    }
}

fn grok_image_resolution(size: Option<&str>, quality: Option<&str>) -> Option<&'static str> {
    if let Some(quality) = quality.map(str::trim).filter(|value| !value.is_empty()) {
        return match quality.to_ascii_lowercase().as_str() {
            "1k" | "low" | "medium" => Some("1k"),
            "2k" | "high" | "4k" => Some("2k"),
            _ => None,
        };
    }
    let size = size?.trim().to_ascii_lowercase();
    match size.as_str() {
        "2048x2048" | "2048x1152" | "1152x2048" | "3840x2160" | "2160x3840" => Some("2k"),
        "1024x1024" | "1536x1024" | "1024x1536" => Some("1k"),
        _ => None,
    }
}

fn grok_video_resolution(size: Option<&str>) -> Option<&'static str> {
    match size?.trim().to_ascii_lowercase().as_str() {
        "480p" => Some("480p"),
        "720p" => Some("720p"),
        "1080p" => Some("1080p"),
        // Media Studio's generic video controls are dimensions/aspect ratios;
        // Grok's gateway accepts a resolution tier and chooses the aspect ratio.
        "854x480" | "480x854" => Some("480p"),
        "1280x720" | "720x1280" | "16:9" | "9:16" => Some("720p"),
        "1920x1080" | "1080x1920" => Some("1080p"),
        _ => None,
    }
}

fn grok_video_aspect_ratio(size: Option<&str>) -> Option<&'static str> {
    match size?.trim().to_ascii_lowercase().as_str() {
        "854x480" | "1280x720" | "1920x1080" | "16:9" => Some("16:9"),
        "480x854" | "720x1280" | "1080x1920" | "9:16" => Some("9:16"),
        _ => None,
    }
}

fn video_size_label(request: &MediaGenerationRequest) -> Option<String> {
    match (
        request
            .video_resolution
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()),
        request
            .video_aspect_ratio
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()),
    ) {
        (Some(resolution), Some(ratio)) => Some(format!("{resolution} · {ratio}")),
        (Some(resolution), None) => Some(resolution.to_owned()),
        (None, Some(ratio)) => Some(ratio.to_owned()),
        (None, None) => request.size.clone(),
    }
}

/// These labels describe actual input positions, including after a UI reorder.
/// Only provider prompts receive this context; saved user prompts stay editable.
fn numbered_reference_prompt(prompt: &str, count: usize, first_last: bool) -> String {
    if count == 0 {
        return prompt.to_owned();
    }
    let frames = if first_last {
        " Image 1 / 图 1 is the first frame; Image 2 / 图 2 is the last frame."
    } else {
        ""
    };
    format!(
        "{prompt}\n\n[Reference image order: {count} images, numbered 1 through {count} in the order attached. 'Image N', '图 N', and ordinal phrases such as 'first image' / '第一张图' refer to that input position.{frames} Use these numbers to identify references; do not render the labels unless the user requests them.]"
    )
}

fn image_reference_label(request: &MediaGenerationRequest, index: usize) -> String {
    if let Some(source) = request.edit_source_image_number {
        if index == 0 {
            return format!("Source Image {source} / 源图 {source} / 图 {source}");
        }
        return format!("Reference Image {index} / 参考图 {index}");
    }
    format!("Image {} / 图 {}", index + 1, index + 1)
}

fn image_reference_prompt(request: &MediaGenerationRequest, count: usize) -> String {
    let prompt = effective_image_prompt(request);
    let Some(target) = request.edit_source_image_number else {
        return numbered_reference_prompt(&prompt, count, false);
    };
    let mapping = (0..count)
        .map(|index| {
            format!(
                "attachment {} = {}",
                index + 1,
                image_reference_label(request, index)
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "{prompt}\n\n[Image edit inputs: {mapping}. Edit only Source Image {target} / 源图 {target} / 图 {target}, supplied as the first attachment. Source Image N / 源图 N / 图 N refer to source numbers in the UI; Reference Image N / 参考图 N refer to the separate reference list. Other source images are processed in separate requests and are not attached here; apply only instructions for this source or for all sources. All later attachments are shared references only, not additional edit targets. Any supplied mask, expansion and colored editing labels belong only to this source. Preserve areas outside its mask. Do not render image numbers or combine images into a collage unless requested.]"
    )
}

fn effective_image_prompt(request: &MediaGenerationRequest) -> String {
    let prompt = request.prompt.trim();
    let Some(requirement) = request.size.as_deref().and_then(image_output_requirement) else {
        return prompt.to_owned();
    };
    format!(
        "{prompt}\n\n[Image output requirement: {requirement}. Preserve the user's requested composition, including any requested margins or borders.]"
    )
}

fn image_output_requirement(size: &str) -> Option<&'static str> {
    match size.trim().to_ascii_lowercase().as_str() {
        "1024x1024" | "1:1" | "square" => {
            Some("render at 1024x1024 pixels with a 1:1 aspect ratio")
        }
        "1536x1024" | "3:2" | "landscape" => {
            Some("render at 1536x1024 pixels with a 3:2 landscape aspect ratio")
        }
        "1024x1536" | "2:3" | "portrait" => {
            Some("render at 1024x1536 pixels with a 2:3 portrait aspect ratio")
        }
        "2048x2048" => Some("render at 2048x2048 pixels with a 1:1 aspect ratio"),
        "2048x1152" => Some("render at 2048x1152 pixels with a 16:9 landscape aspect ratio"),
        "1152x2048" => Some("render at 1152x2048 pixels with a 9:16 portrait aspect ratio"),
        "3840x2160" => Some("render at 3840x2160 pixels with a 16:9 landscape aspect ratio"),
        "2160x3840" => Some("render at 2160x3840 pixels with a 9:16 portrait aspect ratio"),
        "16:9" => Some("use an exact 16:9 widescreen aspect ratio"),
        "9:16" => Some("use an exact 9:16 portrait aspect ratio"),
        "4:3" => Some("use an exact 4:3 landscape aspect ratio"),
        "3:4" => Some("use an exact 3:4 portrait aspect ratio"),
        "21:9" => Some("use an exact 21:9 ultrawide aspect ratio"),
        "9:21" => Some("use an exact 9:21 ultra-tall portrait aspect ratio"),
        _ => None,
    }
}

fn gemini_aspect_ratio(size: &str) -> Option<&'static str> {
    match size.trim().to_ascii_lowercase().as_str() {
        "1024x1024" | "1:1" | "square" => Some("1:1"),
        "1536x1024" | "3:2" | "landscape" => Some("3:2"),
        "1024x1536" | "2:3" | "portrait" => Some("2:3"),
        "2048x2048" => Some("1:1"),
        "2048x1152" | "3840x2160" | "16:9" => Some("16:9"),
        "1152x2048" | "2160x3840" | "9:16" => Some("9:16"),
        "4:3" => Some("4:3"),
        "3:4" => Some("3:4"),
        "21:9" => Some("21:9"),
        "9:21" => Some("9:21"),
        _ => None,
    }
}

fn gemini_video_aspect_ratio(size: &str) -> Option<&'static str> {
    match size.trim().to_ascii_lowercase().as_str() {
        "1280x720" | "1920x1080" | "16:9" | "landscape" => Some("16:9"),
        "720x1280" | "1080x1920" | "9:16" | "portrait" => Some("9:16"),
        _ => None,
    }
}

fn gemini_image_size(quality: &str) -> Option<&'static str> {
    match quality.trim().to_ascii_lowercase().as_str() {
        "1k" | "standard" | "low" | "medium" => Some("1K"),
        "2k" | "high" => Some("2K"),
        "4k" | "ultra" => Some("4K"),
        _ => None,
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    pub(super) fn provider(id: &str, model: &str) -> MediaProvider {
        MediaProvider {
            profile: ProviderProfile {
                id: id.to_owned(),
                name: id.to_owned(),
                base_url: "https://example.test".to_owned(),
                model: model.to_owned(),
                protocol: ProviderProtocol::OpenaiChat,
                allow_unauthenticated: false,
                priority: 100,
                failover_enabled: true,
            },
            api_key: "secret".to_owned(),
        }
    }

    pub(super) struct MockResponse {
        pub(super) method: &'static str,
        pub(super) path: &'static str,
        pub(super) status: u16,
        pub(super) content_type: &'static str,
        pub(super) body: Vec<u8>,
    }

    pub(super) fn mock_sequence(responses: Vec<MockResponse>) -> (String, thread::JoinHandle<()>) {
        mock_sequence_inspecting(responses, |_, _| {})
    }

    pub(super) fn mock_sequence_inspecting<F>(
        responses: Vec<MockResponse>,
        inspect: F,
    ) -> (String, thread::JoinHandle<()>)
    where
        F: Fn(usize, &[u8]) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for (index, response) in responses.into_iter().enumerate() {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                let mut expected_size = None;
                loop {
                    let size = stream.read(&mut buffer).unwrap();
                    if size == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..size]);
                    if expected_size.is_none()
                        && let Some(header_end) =
                            request.windows(4).position(|part| part == b"\r\n\r\n")
                    {
                        let headers = String::from_utf8_lossy(&request[..header_end]);
                        let content_length = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or_default();
                        expected_size = Some(header_end + 4 + content_length);
                    }
                    if expected_size.is_some_and(|size| request.len() >= size) {
                        break;
                    }
                }
                let first_line = String::from_utf8_lossy(&request)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                assert!(
                    first_line.starts_with(&format!("{} {} ", response.method, response.path)),
                    "unexpected request: {first_line}"
                );
                inspect(index, &request);
                let reason = if response.status < 300 { "OK" } else { "Error" };
                let headers = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.status,
                    reason,
                    response.content_type,
                    response.body.len()
                );
                stream.write_all(headers.as_bytes()).unwrap();
                stream.write_all(&response.body).unwrap();
            }
        });
        (format!("http://{address}"), handle)
    }

    pub(super) fn request(kind: MediaKind, count: u32) -> MediaGenerationRequest {
        MediaGenerationRequest {
            profile_id: Some("primary".to_owned()),
            kind,
            model: None,
            protocol: None,
            prompt: "A useful test output".to_owned(),
            count,
            size: None,
            quality: None,
            output_format: None,
            background: None,
            voice: None,
            instructions: None,
            seconds: Some(4),
            video_smart_duration: false,
            video_mode: VideoGenerationMode::Text,
            video_resolution: None,
            video_aspect_ratio: None,
            reference_attachment_ids: Vec::new(),
            edit_source_image_number: None,
            reference_urls: Vec::new(),
            reference_video_urls: Vec::new(),
            reference_audio_urls: Vec::new(),
            video_task_type: None,
            mask_attachment_id: None,
        }
    }

    pub(super) fn temp_storage(name: &str) -> (PathBuf, Database) {
        let root = std::env::temp_dir().join(format!(
            "levelup-media-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let database = Database::open(&root.join("test.sqlite3")).unwrap();
        (root, database)
    }

    #[test]
    fn classifies_and_ranks_current_generation_models() {
        for id in [
            "gemini-nano-banana-2.1",
            "gemini-nano-banana-2.1-image",
            "nano-banana-2.1",
            "GEMINI-NANO-BANANA-2.1",
        ] {
            assert_eq!(classify_media_model(id)[0].0, MediaKind::Image, "{id}");
        }
        assert!(classify_media_model("gemini-3.1-pro").is_empty());
        assert!(
            !classify_media_model("nano-banana-video")
                .iter()
                .any(|(kind, _)| *kind == MediaKind::Image)
        );
        assert_eq!(classify_media_model("gpt-image-2")[0].0, MediaKind::Image);
        assert!(image_rank("gpt-image-2") > image_rank("gpt-image-1.5"));
        assert!(image_rank("gpt-image-2.5-sunburst") > image_rank("gpt-image-2"));
        assert_eq!(classify_media_model("image-01")[0].0, MediaKind::Image);
        assert_eq!(classify_media_model("MiniMax-H3")[0].0, MediaKind::Video);
        assert_eq!(classify_media_model("Seedance-2.5")[0].0, MediaKind::Video);
        assert!(image_rank("gemini-3.1-flash-image") > image_rank("gemini-2.5-flash-image"));
        assert_eq!(
            classify_media_model("gemini-3.1-flash-lite-image")[0].0,
            MediaKind::Image
        );
        assert!(image_rank("gemini-3.1-flash-image") > image_rank("gemini-3.1-flash-lite-image"));
        assert!(image_rank("gemini-3.1-flash-lite-image") > image_rank("gemini-2.5-flash-image"));
        assert_eq!(
            classify_media_model("imagen-4.0-generate-001")[0].0,
            MediaKind::Image
        );
        assert_eq!(classify_media_model("grok-imagine")[0].0, MediaKind::Image);
        assert_eq!(
            classify_media_model("grok-imagine-image-quality")[0].0,
            MediaKind::Image
        );
        assert_eq!(
            classify_media_model("grok-imagine-edit")[0].0,
            MediaKind::Image
        );
        assert_eq!(
            classify_media_model("gpt-4o-mini-tts")[0].0,
            MediaKind::Audio
        );
        assert_eq!(
            classify_media_model("gemini-2.5-flash-preview-tts")[0].0,
            MediaKind::Audio
        );
        assert!(classify_media_model("whisper-1").is_empty());
        assert!(video_rank("sora-2-pro") > video_rank("sora-2"));
        assert_eq!(
            classify_media_model("veo-3.1-generate-preview")[0].0,
            MediaKind::Video
        );
        assert_eq!(
            classify_media_model("grok-imagine-video-1.5")[0].0,
            MediaKind::Video
        );
        assert!(video_rank("veo-3.1-generate-preview") > video_rank("veo-3.0-generate-preview"));
    }

    #[test]
    fn nano_banana_image_catalog_excludes_text_audio_and_video_models() {
        assert_eq!(
            gemini_image_catalog_id("models/gemini-nano-banana-2.1-image"),
            gemini_image_catalog_id("nano-banana-2.1")
        );
        assert_ne!(
            gemini_image_catalog_id("gemini-nano-banana-2.1"),
            gemini_image_catalog_id("gemini-3.1-flash-image")
        );
        for id in [
            "gemini-3.1-pro",
            "gemini-3.8-flash",
            "gpt-5.5",
            "claude-sonnet-4-5",
            "veo-3.1-image-to-video",
            "sora-image",
            "Seedance-2.5-image",
            "MiniMax-H3-image",
            "nano-banana-video",
            "nano-banana-tts",
            "image-transcription",
        ] {
            assert!(
                !classify_media_model(id)
                    .iter()
                    .any(|(kind, _)| *kind == MediaKind::Image),
                "{id} must not appear in Images"
            );
        }
        let mut model = ModelInfo {
            id: "gemini-nano-banana-2.1".to_owned(),
            owned_by: None,
            protocol: Some(ProviderProtocol::OpenaiChat),
            protocols: vec![ProviderProtocol::OpenaiChat],
            supported_generation_methods: Vec::new(),
            input_modalities: vec!["IMAGE".to_owned()],
            output_modalities: vec!["TEXT".to_owned()],
        };
        assert!(classify_catalog_media_model(&model).is_empty());
        model.output_modalities = vec!["VIDEO".to_owned()];
        assert!(classify_catalog_media_model(&model).is_empty());
        model.output_modalities = vec!["TEXT".to_owned(), "IMAGE".to_owned()];
        assert_eq!(classify_catalog_media_model(&model)[0].0, MediaKind::Image);
        model.output_modalities.clear();
        assert_eq!(classify_catalog_media_model(&model)[0].0, MediaKind::Image);
        assert_eq!(
            preferred_media_protocol(&model, &MediaKind::Image, &ProviderProtocol::OpenaiChat),
            ProviderProtocol::OpenaiChat
        );
    }

    #[test]
    fn media_protocol_prefers_native_gemini_route_for_dual_route_models() {
        for (id, kind) in [
            ("gemini-3.1-flash-image", MediaKind::Image),
            ("gemini-3.1-flash-lite-image", MediaKind::Image),
            ("imagen-4.0-generate-001", MediaKind::Image),
            ("veo-3.1-generate-preview", MediaKind::Video),
            ("gemini-2.5-flash-preview-tts", MediaKind::Audio),
        ] {
            let model = ModelInfo {
                id: id.to_owned(),
                owned_by: None,
                protocol: Some(ProviderProtocol::OpenaiResponses),
                protocols: vec![
                    ProviderProtocol::OpenaiResponses,
                    ProviderProtocol::GeminiGenerateContent,
                ],
                supported_generation_methods: Vec::new(),
                input_modalities: Vec::new(),
                output_modalities: Vec::new(),
            };
            assert_eq!(
                preferred_media_protocol(&model, &kind, &ProviderProtocol::OpenaiResponses),
                ProviderProtocol::GeminiGenerateContent,
                "{id} should use its native media route"
            );
        }

        let openai_image = ModelInfo {
            id: "gpt-image-2".to_owned(),
            owned_by: None,
            protocol: Some(ProviderProtocol::OpenaiResponses),
            protocols: vec![
                ProviderProtocol::OpenaiResponses,
                ProviderProtocol::GeminiGenerateContent,
            ],
            supported_generation_methods: Vec::new(),
            input_modalities: Vec::new(),
            output_modalities: Vec::new(),
        };
        assert_eq!(
            preferred_media_protocol(
                &openai_image,
                &MediaKind::Image,
                &ProviderProtocol::OpenaiResponses,
            ),
            ProviderProtocol::OpenaiResponses
        );
    }

    #[test]
    fn media_recommendation_uses_best_route_across_connections() {
        let mut models = vec![
            MediaModelInfo {
                id: "gpt-image-1".to_owned(),
                profile_id: "active".to_owned(),
                profile_name: "Active".to_owned(),
                protocol: ProviderProtocol::OpenaiResponses,
                kind: MediaKind::Image,
                rank: 100,
                recommended: false,
            },
            MediaModelInfo {
                id: "gemini-3.1-flash-image".to_owned(),
                profile_id: "creative".to_owned(),
                profile_name: "Creative".to_owned(),
                protocol: ProviderProtocol::GeminiGenerateContent,
                kind: MediaKind::Image,
                rank: 200,
                recommended: false,
            },
        ];
        mark_recommended_models(&mut models, "active");
        assert!(!models[0].recommended);
        assert!(models[1].recommended);

        models[0].rank = 200;
        mark_recommended_models(&mut models, "active");
        assert!(
            models[0].recommended,
            "active connection should win a rank tie"
        );
        assert!(!models[1].recommended);
    }

    #[test]
    fn catalog_selection_prefers_recommended_model_and_honors_explicit_choice() {
        let providers = vec![
            provider("primary", "text-model"),
            provider("backup", "text-model"),
        ];
        let catalog = MediaCatalog {
            models: vec![
                MediaModelInfo {
                    id: "gpt-image-2".to_owned(),
                    profile_id: "primary".to_owned(),
                    profile_name: "primary".to_owned(),
                    protocol: ProviderProtocol::OpenaiChat,
                    kind: MediaKind::Image,
                    rank: 100,
                    recommended: true,
                },
                MediaModelInfo {
                    id: "gpt-image-1.5".to_owned(),
                    profile_id: "backup".to_owned(),
                    profile_name: "backup".to_owned(),
                    protocol: ProviderProtocol::OpenaiChat,
                    kind: MediaKind::Image,
                    rank: 90,
                    recommended: false,
                },
            ],
            errors: Vec::new(),
        };
        let mut request = MediaGenerationRequest {
            profile_id: None,
            kind: MediaKind::Image,
            model: None,
            protocol: None,
            prompt: "test".to_owned(),
            count: 1,
            size: None,
            quality: None,
            output_format: None,
            background: None,
            voice: None,
            instructions: None,
            seconds: None,
            video_smart_duration: false,
            video_mode: VideoGenerationMode::Text,
            video_resolution: None,
            video_aspect_ratio: None,
            reference_attachment_ids: Vec::new(),
            edit_source_image_number: None,
            reference_urls: Vec::new(),
            reference_video_urls: Vec::new(),
            reference_audio_urls: Vec::new(),
            video_task_type: None,
            mask_attachment_id: None,
        };
        let selected = selection_candidates(&providers, &catalog, &request);
        assert_eq!(selected[0].model, "gpt-image-2");
        request.profile_id = Some("backup".to_owned());
        request.model = Some("gpt-image-1.5".to_owned());
        let selected = selection_candidates(&providers, &catalog, &request);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].provider.profile.id, "backup");
    }

    #[test]
    fn catalog_selection_preserves_model_level_gemini_protocol() {
        let providers = vec![provider("gateway", "gpt-5.6-sol")];
        let catalog = MediaCatalog {
            models: vec![MediaModelInfo {
                id: "gemini-3.1-flash-image".to_owned(),
                profile_id: "gateway".to_owned(),
                profile_name: "Gateway".to_owned(),
                protocol: ProviderProtocol::GeminiGenerateContent,
                kind: MediaKind::Image,
                rank: 100,
                recommended: true,
            }],
            errors: Vec::new(),
        };
        let mut request = request(MediaKind::Image, 1);
        request.profile_id = Some("gateway".to_owned());
        request.model = Some("gemini-3.1-flash-image".to_owned());

        let selected = selection_candidates(&providers, &catalog, &request);
        assert_eq!(selected.len(), 1);
        assert_eq!(
            selected[0].protocol,
            ProviderProtocol::GeminiGenerateContent
        );
        assert_eq!(
            selected[0].provider.profile.protocol,
            ProviderProtocol::OpenaiChat
        );
    }

    #[test]
    fn normalizes_openai_and_gemini_image_payloads() {
        let openai = json!({"data": [{"b64_json": "aGVsbG8=", "revised_prompt": "better"}]});
        let parsed = parse_image_sources(&openai).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].revised_prompt.as_deref(), Some("better"));

        let gemini = json!({"candidates": [{"content": {"parts": [{"inlineData": {"mimeType": "image/png", "data": "aGVsbG8="}}]}}]});
        let parsed = parse_image_sources(&gemini).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].mime_type.as_deref(), Some("image/png"));
        let wrapped_gemini = json!({
            "response": {
                "result": {
                    "candidates": [{
                        "content": {
                            "parts": [{
                                "imageData": {
                                    "mimeType": "image/png",
                                    "data": "aGVsbG8="
                                }
                            }]
                        }
                    }]
                }
            }
        });
        let parsed = parse_image_sources(&wrapped_gemini).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].mime_type.as_deref(), Some("image/png"));
        let data_uri = json!({
            "choices": [{
                "message": {
                    "content": "![generated](data:image/png;base64,aGVsbG8=)"
                }
            }]
        });
        let parsed = parse_image_sources(&data_uri).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0].url.as_deref(),
            Some("data:image/png;base64,aGVsbG8=")
        );
        let mixed = b"{\"error\":{\"message\":\"Upstream request failed\"}}event: error\ndata: {\"error\":{\"message\":\"Upstream request failed\"}}";
        assert_eq!(provider_error_detail(mixed), "Upstream request failed");
    }

    #[test]
    fn accepts_extensionless_image_urls_without_collecting_metadata_urls() {
        let url = "https://cdn.example.com/download/123?signature=example";
        let payload = json!({
            "created": 1710000000,
            "data": [
                {"url": url, "revised_prompt": "Refined"},
                {"url": "https://cdn.example.com/output.png"},
                {"b64_json": "aGVsbG8=", "url": url}
            ],
            "metadata": {"data": [{"url": "https://example.com/status/123"}]}
        });
        let sources = parse_image_sources(&payload).unwrap();
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0].url.as_deref(), Some(url));
        assert_eq!(sources[0].revised_prompt.as_deref(), Some("Refined"));
        assert_eq!(sources[2].base64.as_deref(), Some("aGVsbG8="));

        for payload in [
            json!({"data": {"url": "https://example.com/status/123"}}),
            json!({"data": [], "metadata": {"url": "https://example.com/status/123"}}),
            json!({"metadata": {"data": [{"url": "https://example.com/status/123"}]}}),
        ] {
            assert!(matches!(
                parse_image_sources(&payload),
                Err(message) if message == "The provider returned no image output"
            ));
        }
    }

    #[test]
    fn transparency_intent_and_gpt_image_2_compatibility_are_enforced_locally() {
        assert!(!prompt_requests_transparency("一只可爱的像素小猫"));
        assert!(prompt_requests_transparency(
            "一只可爱的像素小猫，透明背景 PNG"
        ));
        let mut request = request(MediaKind::Image, 1);
        request.background = Some("transparent".to_owned());
        assert!(validate_model_request("gpt-image-2", &request, &[]).is_err());
        assert!(validate_model_request("gpt-image-1.5", &request, &[]).is_ok());
    }

    #[test]
    fn reinforces_image_dimensions_in_provider_prompts_and_native_config() {
        let mut request = request(MediaKind::Image, 1);
        request.prompt = "A cinematic city".to_owned();
        request.size = Some("21:9".to_owned());
        let prompt = effective_image_prompt(&request);
        assert!(prompt.starts_with("A cinematic city"));
        assert!(prompt.contains("exact 21:9 ultrawide aspect ratio"));
        assert!(!prompt.contains("without letterboxing, blank margins"));
        assert!(prompt.contains("Preserve the user's requested composition"));
        assert_eq!(gemini_aspect_ratio("21:9"), Some("21:9"));
        assert_eq!(gemini_aspect_ratio("9:21"), Some("9:21"));
        for ratio in ["4:3", "3:4"] {
            request.size = Some(ratio.to_owned());
            assert!(effective_image_prompt(&request).contains(ratio));
            assert_eq!(gemini_aspect_ratio(ratio), Some(ratio));
        }

        request.size = Some("1024x1536".to_owned());
        assert!(effective_image_prompt(&request).contains("1024x1536 pixels"));
        request.size = Some("2048x1152".to_owned());
        assert!(effective_image_prompt(&request).contains("2048x1152 pixels"));
        assert_eq!(gemini_aspect_ratio("2048x1152"), Some("16:9"));
        assert_eq!(gemini_aspect_ratio("1152x2048"), Some("9:16"));
        assert_eq!(gemini_aspect_ratio("2048x2048"), Some("1:1"));
        assert_eq!(gemini_aspect_ratio("3840x2160"), Some("16:9"));
        assert_eq!(gemini_aspect_ratio("2160x3840"), Some("9:16"));
        assert_eq!(grok_image_aspect_ratio("2048x1152"), Some("16:9"));
        assert_eq!(grok_image_aspect_ratio("21:9"), None);
        assert_eq!(grok_image_resolution(Some("2048x1152"), None), Some("2k"));
        assert_eq!(
            grok_image_resolution(Some("1024x1024"), Some("high")),
            Some("2k")
        );
        assert_eq!(grok_video_aspect_ratio(Some("720x1280")), Some("9:16"));
        assert_eq!(grok_video_resolution(Some("720x1280")), Some("720p"));
        request.size = Some("auto".to_owned());
        assert_eq!(effective_image_prompt(&request), "A cinematic city");
        request.size = None;
        assert_eq!(effective_image_prompt(&request), "A cinematic city");
    }

    #[test]
    fn builds_grok_video_payloads_for_each_supported_reference_mode() {
        let image = ManagedReference {
            file_name: "reference.png".to_owned(),
            mime_type: "image/png".to_owned(),
            bytes: b"\x89PNG\r\n\x1a\nreference".to_vec(),
            kind: AttachmentKind::Image,
        };
        let mut request = request(MediaKind::Video, 1);
        request.video_mode = VideoGenerationMode::Image;
        request.video_resolution = Some("1080p".to_owned());
        request.video_aspect_ratio = Some("9:16".to_owned());
        request.seconds = Some(12);
        assert!(
            validate_model_request(
                "grok-imagine-video-1.5",
                &request,
                std::slice::from_ref(&image),
            )
            .is_ok()
        );
        let (path, body) = grok_video_request(
            "grok-imagine-video-1.5",
            &request,
            std::slice::from_ref(&image),
        )
        .unwrap();
        assert_eq!(path, "/v1/videos/generations");
        assert!(
            body.pointer("/image/url")
                .and_then(Value::as_str)
                .is_some_and(|value| value.starts_with("data:image/png;base64,"))
        );
        assert_eq!(
            body.get("resolution").and_then(Value::as_str),
            Some("1080p")
        );
        assert_eq!(
            body.get("aspect_ratio").and_then(Value::as_str),
            Some("9:16")
        );

        request.video_mode = VideoGenerationMode::Reference;
        request.video_resolution = Some("720p".to_owned());
        request.seconds = Some(10);
        let mut second_image = image.clone();
        second_image.bytes = b"\x89PNG\r\n\x1a\nsecond-reference".to_vec();
        let references = vec![second_image.clone(), image.clone()];
        assert!(validate_model_request("grok-imagine-video", &request, &references).is_ok());
        let (_, body) = grok_video_request("grok-imagine-video", &request, &references).unwrap();
        assert_eq!(
            body.get("reference_images")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );
        assert!(body.get("image").is_none());
        assert_eq!(
            body["reference_images"][0]["url"],
            reference_data_url(&second_image)
        );
        assert_eq!(
            body["reference_images"][1]["url"],
            reference_data_url(&image)
        );
        assert!(
            body["prompt"]
                .as_str()
                .unwrap()
                .contains("Reference image order: 2 images")
        );

        let video = ManagedReference {
            file_name: "source.mp4".to_owned(),
            mime_type: "video/mp4".to_owned(),
            bytes: b"\0\0\0\x18ftypisom".to_vec(),
            kind: AttachmentKind::Video,
        };
        request.video_mode = VideoGenerationMode::Video;
        request.seconds = Some(8);
        let (path, body) =
            grok_video_request("grok-imagine-video", &request, std::slice::from_ref(&video))
                .unwrap();
        assert_eq!(path, "/v1/videos/edits");
        assert!(
            body.pointer("/video/url")
                .and_then(Value::as_str)
                .is_some_and(|value| value.starts_with("data:video/mp4;base64,"))
        );
        assert!(body.get("duration").is_none());
        assert_eq!(body["prompt"], request.prompt.trim());
        assert!(body.get("resolution").is_none());
        assert!(body.get("aspect_ratio").is_none());

        request.video_mode = VideoGenerationMode::Text;
        assert!(validate_model_request("grok-imagine-video-1.5", &request, &[]).is_err());
    }

    #[test]
    fn wraps_pcm_as_browser_playable_wav() {
        let wav = pcm16_to_wav(&[0, 0, 1, 0], 24_000, 1);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 48);
    }

    #[tokio::test]
    async fn openai_image_controls_preserve_existing_fields_for_json_and_multipart() {
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nmock-image");
        for model in ["gpt-image-2", "gpt-image-2.5"] {
            for with_reference in [false, true] {
                for (size, quality, size_key, quality_key, expected_quality) in [
                    ("16:9", "2K", "size", "quality", "2K"),
                    ("3:4", "4k", "size", "quality", "4k"),
                    ("2048x1152", "high", "size", "quality", "high"),
                ] {
                    let (base_url, server) =
                        mock_sequence_inspecting(
                            vec![MockResponse {
                                method: "POST",
                                path: if with_reference {
                                    "/v1/images/edits"
                                } else {
                                    "/v1/images/generations"
                                },
                                status: 200,
                                content_type: "application/json",
                                body: json!({ "data": [{ "b64_json": encoded }] })
                                    .to_string()
                                    .into_bytes(),
                            }],
                            move |_, bytes| {
                                let raw = String::from_utf8_lossy(bytes);
                                let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
                                if with_reference {
                                    assert!(
                                        headers
                                            .to_ascii_lowercase()
                                            .contains("multipart/form-data; boundary=")
                                    );
                                    assert!(body.contains(&format!(
                                        "name=\"{size_key}\"\r\n\r\n{size}\r\n"
                                    )));
                                    assert!(body.contains(&format!(
                                        "name=\"{quality_key}\"\r\n\r\n{expected_quality}\r\n"
                                    )));
                                    assert!(
                                        body.contains("name=\"image\"; filename=\"reference.png\"")
                                    );
                                    assert!(body.contains("exact-reference-bytes"));
                                    assert!(body.contains("两只杯子，左红右蓝，保留白边"));
                                    assert!(!body.contains("name=\"aspect_ratio\""));
                                    assert!(!body.contains("name=\"resolution\""));
                                } else {
                                    let value: Value = serde_json::from_str(body).unwrap();
                                    assert_eq!(value[size_key], size);
                                    assert_eq!(value[quality_key], expected_quality);
                                    assert_eq!(value["model"], model);
                                    assert!(value.get("aspect_ratio").is_none());
                                    assert!(value.get("resolution").is_none());
                                    assert_eq!(value["n"], 1);
                                    assert!(
                                        value["prompt"]
                                            .as_str()
                                            .unwrap()
                                            .starts_with("两只杯子，左红右蓝，保留白边")
                                    );
                                }
                            },
                        );
                    let mut provider = provider("primary", model);
                    provider.profile.base_url = base_url;
                    let mut request = request(MediaKind::Image, 1);
                    request.prompt = "两只杯子，左红右蓝，保留白边".to_owned();
                    request.size = Some(size.to_owned());
                    request.quality = Some(quality.to_owned());
                    let references = if with_reference {
                        vec![ManagedReference {
                            file_name: "reference.png".to_owned(),
                            mime_type: "image/png".to_owned(),
                            bytes: b"exact-reference-bytes".to_vec(),
                            kind: AttachmentKind::Image,
                        }]
                    } else {
                        Vec::new()
                    };
                    let blobs = call_openai_images(
                        &Client::new(),
                        &provider,
                        model,
                        &request,
                        &references,
                        None,
                    )
                    .await
                    .unwrap();
                    assert_eq!(blobs.len(), 1);
                    server.join().unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn generates_and_persists_an_openai_image() {
        let png = b"\x89PNG\r\n\x1a\nmock-image";
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        let body = json!({ "data": [{ "b64_json": encoded, "revised_prompt": "Refined" }] })
            .to_string()
            .into_bytes();
        let (base_url, server) = mock_sequence(vec![MockResponse {
            method: "POST",
            path: "/v1/images/generations",
            status: 200,
            content_type: "application/json",
            body,
        }]);
        let mut provider = provider("primary", "gpt-image-2");
        provider.profile.base_url = base_url;
        let selection = MediaSelection {
            provider,
            model: "gpt-image-2".to_owned(),
            protocol: ProviderProtocol::OpenaiChat,
        };
        let (root, database) = temp_storage("image");
        let storage = root.join("media");
        let result = generate_batch(
            &Client::new(),
            &storage,
            &database,
            &selection,
            &request(MediaKind::Image, 1),
            Some("thread-1"),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(result.assets.len(), 1);
        assert_eq!(result.assets[0].status, MediaStatus::Completed);
        assert_eq!(result.assets[0].revised_prompt.as_deref(), Some("Refined"));
        assert!(Path::new(result.assets[0].file_path.as_deref().unwrap()).is_file());
        assert_eq!(database.list_media_assets(10).unwrap().len(), 1);
        let exported = root.join("exported.png");
        export_asset(&database, &storage, &result.assets[0].id, &exported)
            .await
            .unwrap();
        assert_eq!(std::fs::read(exported).unwrap(), png);
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn openai_generations_and_edits_download_extensionless_image_urls() {
        let png = b"\x89PNG\r\n\x1a\nmock-image";
        let reference = ManagedReference {
            file_name: "reference.png".to_owned(),
            mime_type: "image/png".to_owned(),
            bytes: png.to_vec(),
            kind: AttachmentKind::Image,
        };
        for references in [&[][..], std::slice::from_ref(&reference)] {
            let (download_base, download_server) = mock_sequence_inspecting(
                vec![MockResponse {
                    method: "GET",
                    path: "/download/123?signature=example",
                    status: 200,
                    content_type: "application/octet-stream",
                    body: png.to_vec(),
                }],
                |_, bytes| {
                    assert!(
                        !String::from_utf8_lossy(bytes)
                            .to_ascii_lowercase()
                            .contains("authorization:")
                    );
                },
            );
            let (base_url, server) = mock_sequence(vec![MockResponse {
                method: "POST",
                path: if references.is_empty() {
                    "/v1/images/generations"
                } else {
                    "/v1/images/edits"
                },
                status: 200,
                content_type: "application/json",
                body: json!({"data": [{
                    "url": format!("{download_base}/download/123?signature=example"),
                    "revised_prompt": "Refined"
                }]})
                .to_string()
                .into_bytes(),
            }]);
            let mut provider = provider("primary", "gpt-image-2");
            provider.profile.base_url = base_url;
            let blobs = call_openai_images(
                &Client::new(),
                &provider,
                "gpt-image-2",
                &request(MediaKind::Image, 1),
                references,
                None,
            )
            .await
            .unwrap();
            assert_eq!(blobs.len(), 1);
            assert_eq!(blobs[0].bytes, png);
            assert_eq!(blobs[0].mime_type, "image/png");
            assert_eq!(blobs[0].revised_prompt.as_deref(), Some("Refined"));
            server.join().unwrap();
            download_server.join().unwrap();
        }
    }

    #[tokio::test]
    async fn generates_and_persists_a_grok_image_with_native_options() {
        let png = b"\x89PNG\r\n\x1a\nmock-grok-image";
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        let body = json!({ "data": [{ "b64_json": encoded }] })
            .to_string()
            .into_bytes();
        let (base_url, server) = mock_sequence_inspecting(
            vec![MockResponse {
                method: "POST",
                path: "/v1/images/generations",
                status: 200,
                content_type: "application/json",
                body,
            }],
            |_, request| {
                let request = String::from_utf8_lossy(request);
                let body = request.split_once("\r\n\r\n").unwrap().1;
                let value: Value = serde_json::from_str(body).unwrap();
                assert_eq!(
                    value.get("model").and_then(Value::as_str),
                    Some("grok-imagine-image-quality")
                );
                assert_eq!(
                    value.get("aspect_ratio").and_then(Value::as_str),
                    Some("16:9")
                );
                assert_eq!(value.get("resolution").and_then(Value::as_str), Some("2k"));
                assert_eq!(
                    value.get("response_format").and_then(Value::as_str),
                    Some("b64_json")
                );
                assert!(value.get("size").is_none());
                assert!(value.get("quality").is_none());
            },
        );
        let mut provider = provider("grok", "grok-imagine-image-quality");
        provider.profile.base_url = base_url;
        let selection = MediaSelection {
            provider,
            model: "grok-imagine-image-quality".to_owned(),
            protocol: ProviderProtocol::OpenaiChat,
        };
        let (root, database) = temp_storage("grok-image");
        let storage = root.join("media");
        let mut request = request(MediaKind::Image, 1);
        request.size = Some("2048x1152".to_owned());
        let result = generate_batch(
            &Client::new(),
            &storage,
            &database,
            &selection,
            &request,
            Some("thread-grok-image"),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(result.assets.len(), 1);
        assert_eq!(
            std::fs::read(result.assets[0].file_path.as_deref().unwrap()).unwrap(),
            png
        );
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn splits_multiple_openai_generations_into_single_output_requests() {
        let first =
            base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nmock-image-one");
        let second =
            base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nmock-image-two");
        let responses = [first, second]
            .into_iter()
            .map(|encoded| MockResponse {
                method: "POST",
                path: "/v1/images/generations",
                status: 200,
                content_type: "application/json",
                body: json!({ "data": [{ "b64_json": encoded }] })
                    .to_string()
                    .into_bytes(),
            })
            .collect();
        let (base_url, server) = mock_sequence_inspecting(responses, |_, request| {
            let request = String::from_utf8_lossy(request);
            let body = request.split_once("\r\n\r\n").unwrap().1;
            let value: Value = serde_json::from_str(body).unwrap();
            assert_eq!(value.get("n").and_then(Value::as_u64), Some(1));
        });
        let mut provider = provider("primary", "gpt-image-2");
        provider.profile.base_url = base_url;
        let selection = MediaSelection {
            provider,
            model: "gpt-image-2".to_owned(),
            protocol: ProviderProtocol::OpenaiChat,
        };
        let (root, database) = temp_storage("openai-image-multiple");
        let result = generate_batch(
            &Client::new(),
            &root.join("media"),
            &database,
            &selection,
            &request(MediaKind::Image, 2),
            None,
            &[],
        )
        .await
        .unwrap();

        assert_eq!(result.assets.len(), 2);
        assert!(result.errors.is_empty());
        assert!(result.assets.iter().all(|asset| asset.count == 2));
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn splits_multiple_openai_edits_into_single_output_requests() {
        let first =
            base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nmock-edit-one");
        let second =
            base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nmock-edit-two");
        let responses = [first, second]
            .into_iter()
            .map(|encoded| MockResponse {
                method: "POST",
                path: "/v1/images/edits",
                status: 200,
                content_type: "application/json",
                body: json!({ "data": [{ "b64_json": encoded }] })
                    .to_string()
                    .into_bytes(),
            })
            .collect();
        let (base_url, server) = mock_sequence_inspecting(responses, |_, request| {
            let request = String::from_utf8_lossy(request);
            assert!(request.contains("name=\"n\"\r\n\r\n1\r\n"));
            assert!(!request.contains("name=\"n\"\r\n\r\n2\r\n"));
            assert!(request.contains("Reference image order: 2 images"));
            assert!(
                request.find("mock-reference-z").unwrap()
                    < request.find("mock-reference-a").unwrap()
            );
        });
        let mut provider = provider("primary", "gpt-image-2");
        provider.profile.base_url = base_url;
        let selection = MediaSelection {
            provider,
            model: "gpt-image-2".to_owned(),
            protocol: ProviderProtocol::OpenaiChat,
        };
        let references = ["z", "a"].map(|name| ManagedReference {
            file_name: format!("{name}.png"),
            mime_type: "image/png".to_owned(),
            bytes: format!("mock-reference-{name}").into_bytes(),
            kind: AttachmentKind::Image,
        });
        let (root, database) = temp_storage("openai-edit-multiple");
        let result = generate_batch(
            &Client::new(),
            &root.join("media"),
            &database,
            &selection,
            &request(MediaKind::Image, 2),
            None,
            &references,
        )
        .await
        .unwrap();

        assert_eq!(result.assets.len(), 2);
        assert!(result.errors.is_empty());
        assert!(
            result
                .assets
                .iter()
                .all(|asset| asset.prompt == "A useful test output")
        );
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn sends_each_edit_target_first_with_its_mask_and_original_ui_numbers() {
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nmock-masked-edit");
        let (base_url, server) = mock_sequence_inspecting(
            vec![MockResponse {
                method: "POST",
                path: "/v1/images/edits",
                status: 200,
                content_type: "application/json",
                body: json!({ "data": [{ "b64_json": encoded }] })
                    .to_string()
                    .into_bytes(),
            }],
            |_, request| {
                let request = String::from_utf8_lossy(request);
                assert!(request.contains("name=\"image\""));
                assert!(request.contains("name=\"mask\""));
                assert!(request.contains("filename=\"mask.png\""));
                assert!(request.contains("Content-Type: image/png"));
                assert!(request.contains("attachment 1 = Source Image 2 / 源图 2 / 图 2; attachment 2 = Reference Image 1 / 参考图 1"));
                assert!(request.contains("Edit only Source Image 2 / 源图 2"));
                assert!(
                    request.find("filename=\"target-two.png\"").unwrap()
                        < request.find("filename=\"reference.png\"").unwrap()
                );
                assert_eq!(request.matches("name=\"mask\"").count(), 1);
                assert!(request.contains("mock-target-two-mask"));
            },
        );
        let mut provider = provider("primary", "gpt-image-1.5");
        provider.profile.base_url = base_url;
        let selection = MediaSelection {
            provider,
            model: "gpt-image-1.5".to_owned(),
            protocol: ProviderProtocol::OpenaiChat,
        };
        let reference = ManagedReference {
            file_name: "reference.png".to_owned(),
            mime_type: "image/png".to_owned(),
            bytes: b"\x89PNG\r\n\x1a\nmock-reference".to_vec(),
            kind: AttachmentKind::Image,
        };
        let mask = ManagedReference {
            file_name: "mask.png".to_owned(),
            mime_type: "image/png".to_owned(),
            bytes: b"\x89PNG\r\n\x1a\nmock-target-two-mask".to_vec(),
            kind: AttachmentKind::Image,
        };
        let target = ManagedReference {
            file_name: "target-two.png".to_owned(),
            mime_type: "image/png".to_owned(),
            bytes: b"\x89PNG\r\n\x1a\nmock-target-two".to_vec(),
            kind: AttachmentKind::Image,
        };
        let mut edit_request = request(MediaKind::Image, 1);
        edit_request.edit_source_image_number = Some(2);
        let (root, database) = temp_storage("openai-masked-edit");
        let result = generate_batch_with_mask(
            &Client::new(),
            &root.join("media"),
            &database,
            &selection,
            &edit_request,
            None,
            &[target, reference],
            Some(&mask),
        )
        .await
        .unwrap();

        assert_eq!(result.assets.len(), 1);
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_masks_without_a_source_or_with_a_non_png_format() {
        let image_mask = ManagedReference {
            file_name: "mask.png".to_owned(),
            mime_type: "image/png".to_owned(),
            bytes: vec![0; 8],
            kind: AttachmentKind::Image,
        };
        assert!(
            validate_request(&request(MediaKind::Image, 1), &[], Some(&image_mask))
                .unwrap_err()
                .contains("source image")
        );

        let reference = ManagedReference {
            file_name: "reference.png".to_owned(),
            mime_type: "image/png".to_owned(),
            bytes: vec![0; 8],
            kind: AttachmentKind::Image,
        };
        let jpeg_mask = ManagedReference {
            file_name: "mask.jpg".to_owned(),
            mime_type: "image/jpeg".to_owned(),
            bytes: vec![0; 8],
            kind: AttachmentKind::Image,
        };
        assert!(
            validate_request(
                &request(MediaKind::Image, 1),
                &[reference],
                Some(&jpeg_mask)
            )
            .unwrap_err()
            .contains("PNG")
        );
    }

    #[test]
    fn rejects_invalid_edit_target_numbers_and_non_image_targets() {
        let reference = ManagedReference {
            file_name: "one.png".to_owned(),
            mime_type: "image/png".to_owned(),
            bytes: vec![0; 8],
            kind: AttachmentKind::Image,
        };
        let mut edit_request = request(MediaKind::Image, 1);
        edit_request.edit_source_image_number = Some(0);
        assert!(
            validate_request(&edit_request, std::slice::from_ref(&reference), None)
                .unwrap_err()
                .contains("target")
        );
        edit_request.edit_source_image_number = Some(1);
        assert!(validate_request(&edit_request, std::slice::from_ref(&reference), None).is_ok());
        edit_request.edit_source_image_number = Some(20);
        assert!(validate_request(&edit_request, std::slice::from_ref(&reference), None).is_ok());
        assert!(validate_request(&edit_request, &[], None).is_err());
        edit_request.kind = MediaKind::Video;
        assert!(
            validate_request(&edit_request, &[reference], None)
                .unwrap_err()
                .contains("target")
        );
    }

    #[tokio::test]
    async fn gemini_edit_keeps_source_number_separate_from_shared_reference_numbers() {
        let (base_url, server) = mock_sequence_inspecting(
            vec![MockResponse {
                method: "POST",
                path: "/v1beta/models/gemini-3.1-flash-image:generateContent",
                status: 200,
                content_type: "application/json",
                body: json!({"candidates": [{"content": {"parts": [{"inlineData": {
                    "mimeType": "image/png", "data": base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nresult")
                }}]}}]}).to_string().into_bytes(),
            }],
            |_, request| {
                let text = String::from_utf8_lossy(request);
                let body: Value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
                let parts = body["contents"][0]["parts"].as_array().unwrap();
                let prompt = parts[0]["text"].as_str().unwrap();
                assert!(prompt.contains("attachment 1 = Source Image 2 / 源图 2 / 图 2; attachment 2 = Reference Image 1 / 参考图 1"));
                assert!(!prompt.contains("numbered 1 through"));
                assert_eq!(parts[1]["text"], "Source Image 2 / 源图 2 / 图 2:");
                assert_eq!(parts[2]["inlineData"]["data"], "Yg==");
                assert_eq!(parts[3]["text"], "Reference Image 1 / 参考图 1:");
                assert_eq!(parts[4]["inlineData"]["data"], "YQ==");
            },
        );
        let mut provider = provider("gemini", "gemini-3.1-flash-image");
        provider.profile.base_url = base_url;
        let selection = MediaSelection {
            provider,
            model: "gemini-3.1-flash-image".to_owned(),
            protocol: ProviderProtocol::GeminiGenerateContent,
        };
        let mut edit_request = request(MediaKind::Image, 1);
        edit_request.edit_source_image_number = Some(2);
        let references = ["b", "a"].map(|name| ManagedReference {
            file_name: format!("{name}.png"),
            mime_type: "image/png".to_owned(),
            bytes: name.as_bytes().to_vec(),
            kind: AttachmentKind::Image,
        });
        let (root, database) = temp_storage("gemini-edit-target");
        let result = generate_batch(
            &Client::new(),
            &root.join("media"),
            &database,
            &selection,
            &edit_request,
            None,
            &references,
        )
        .await
        .unwrap();
        assert_eq!(result.assets.len(), 1);
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn nano_banana_catalog_alias_uses_confirmed_native_route_and_image_options() {
        let (base_url, server) = mock_sequence_inspecting(
            vec![
                MockResponse { method: "GET", path: "/v1/models", status: 200, content_type: "application/json", body: br#"{"data":[{"id":"gemini-nano-banana-2.1"}]}"#.to_vec() },
                MockResponse { method: "GET", path: "/v1beta/models", status: 200, content_type: "application/json", body: br#"{"models":[{"name":"models/nano-banana-2.1","supportedGenerationMethods":["generateContent"]}]}"#.to_vec() },
                MockResponse { method: "POST", path: "/v1beta/models/gemini-nano-banana-2.1:generateContent", status: 200, content_type: "application/json", body: br#"{"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":"aW1hZ2U="}}]}}]}"#.to_vec() },
            ],
            |index, request| {
                if index != 2 { return; }
                let text = String::from_utf8_lossy(request);
                let body: Value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(body["generationConfig"]["responseModalities"], json!(["TEXT", "IMAGE"]));
                assert_eq!(body["generationConfig"]["imageConfig"]["imageSize"], "2K");
                assert_eq!(body["generationConfig"]["imageConfig"]["aspectRatio"], "16:9");
            },
        );
        let mut provider = provider("primary", "gemini-nano-banana-2.1");
        provider.profile.base_url = format!("{base_url}/v1");
        provider.profile.protocol = ProviderProtocol::OpenaiChat;
        let providers = vec![provider];
        let client = Client::new();
        let catalog = discover_catalog(&client, &providers, "primary").await;
        assert!(catalog.errors.is_empty());
        let mut req = request(MediaKind::Image, 1);
        req.model = Some("gemini-nano-banana-2.1".to_owned());
        req.quality = Some("high".to_owned());
        req.size = Some("2048x1152".to_owned());
        let selections = selection_candidates(&providers, &catalog, &req);
        let selection = &selections[0];
        assert_eq!(selection.model, "gemini-nano-banana-2.1");
        assert_eq!(selection.protocol, ProviderProtocol::GeminiGenerateContent);
        let (root, database) = temp_storage("nano-banana-native");
        let result = generate_batch(
            &client,
            &root.join("media"),
            &database,
            selection,
            &req,
            None,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(result.assets.len(), 1);
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn nano_banana_chat_fallback_preserves_image_options() {
        let (base_url, server) = mock_sequence_inspecting(
            vec![MockResponse {
                method: "POST",
                path: "/v1/chat/completions",
                status: 200,
                content_type: "application/json",
                body: br#"{"choices":[]}"#.to_vec(),
            }],
            |_, request| {
                let text = String::from_utf8_lossy(request);
                let body: Value =
                    serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(body["model"], "gemini-nano-banana-2.1");
                assert_eq!(
                    body["image_config"],
                    json!({"image_size":"4K", "aspect_ratio":"9:16"})
                );
            },
        );
        let mut provider = provider("primary", "gemini-nano-banana-2.1");
        provider.profile.base_url = base_url;
        let mut req = request(MediaKind::Image, 1);
        req.quality = Some("ultra".to_owned());
        req.size = Some("9:16".to_owned());
        call_openai_chat_image(&Client::new(), &provider, "gemini-nano-banana-2.1", &req)
            .await
            .unwrap();
        server.join().unwrap();
    }

    #[tokio::test]
    async fn generates_and_persists_a_native_gemini_image() {
        let png = b"\x89PNG\r\n\x1a\nmock-gemini-image";
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        let body = json!({
            "candidates": [{
                "content": { "parts": [{
                    "inlineData": { "mimeType": "image/png", "data": encoded }
                }]}
            }]
        })
        .to_string()
        .into_bytes();
        let (base_url, server) = mock_sequence_inspecting(
            vec![MockResponse {
                method: "POST",
                path: "/v1beta/models/gemini-3.1-flash-image:generateContent",
                status: 200,
                content_type: "application/json",
                body,
            }],
            |_, request| {
                let text = String::from_utf8_lossy(request);
                let body: Value =
                    serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
                let parts = body["contents"][0]["parts"].as_array().unwrap();
                assert!(
                    parts[0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("Reference image order: 2 images")
                );
                assert_eq!(parts[1]["text"], "Image 1 / 图 1:");
                assert_eq!(parts[2]["inlineData"]["data"], "eg==");
                assert_eq!(parts[3]["text"], "Image 2 / 图 2:");
                assert_eq!(parts[4]["inlineData"]["data"], "YQ==");
            },
        );
        let mut provider = provider("gemini", "gemini-3.1-flash-image");
        provider.profile.base_url = format!("{base_url}/v1");
        provider.profile.protocol = ProviderProtocol::GeminiGenerateContent;
        let selection = MediaSelection {
            provider,
            model: "gemini-3.1-flash-image".to_owned(),
            protocol: ProviderProtocol::GeminiGenerateContent,
        };
        let (root, database) = temp_storage("gemini-image");
        let storage = root.join("media");
        let references = ["z", "a"].map(|name| ManagedReference {
            file_name: format!("{name}.png"),
            mime_type: "image/png".to_owned(),
            bytes: name.as_bytes().to_vec(),
            kind: AttachmentKind::Image,
        });
        let result = generate_batch(
            &Client::new(),
            &storage,
            &database,
            &selection,
            &request(MediaKind::Image, 1),
            None,
            &references,
        )
        .await
        .unwrap();
        assert_eq!(result.assets.len(), 1);
        assert_eq!(result.assets[0].status, MediaStatus::Completed);
        assert_eq!(
            std::fs::read(result.assets[0].file_path.as_deref().unwrap()).unwrap(),
            png
        );
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn generates_and_persists_a_native_imagen_prediction() {
        let png = b"\x89PNG\r\n\x1a\nmock-imagen-image";
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        let body = json!({
            "predictions": [{
                "bytesBase64Encoded": encoded,
                "mimeType": "image/png"
            }]
        })
        .to_string()
        .into_bytes();
        let (base_url, server) = mock_sequence_inspecting(
            vec![MockResponse {
                method: "POST",
                path: "/v1beta/models/imagen-4.0-generate-001:predict",
                status: 200,
                content_type: "application/json",
                body,
            }],
            |_, request| {
                let request = String::from_utf8_lossy(request);
                let body = request.split_once("\r\n\r\n").unwrap().1;
                let value: Value = serde_json::from_str(body).unwrap();
                assert_eq!(
                    value
                        .pointer("/parameters/sampleCount")
                        .and_then(Value::as_u64),
                    Some(1)
                );
                assert_eq!(
                    value
                        .pointer("/parameters/aspectRatio")
                        .and_then(Value::as_str),
                    Some("16:9")
                );
                assert!(
                    value
                        .pointer("/instances/0/prompt")
                        .and_then(Value::as_str)
                        .is_some_and(|prompt| prompt.contains("16:9"))
                );
            },
        );
        let mut provider = provider("gemini", "imagen-4.0-generate-001");
        provider.profile.base_url = format!("{base_url}/v1");
        provider.profile.protocol = ProviderProtocol::OpenaiResponses;
        let selection = MediaSelection {
            provider,
            model: "imagen-4.0-generate-001".to_owned(),
            protocol: ProviderProtocol::GeminiGenerateContent,
        };
        let (root, database) = temp_storage("imagen-image");
        let mut request = request(MediaKind::Image, 1);
        request.size = Some("16:9".to_owned());
        let result = generate_batch(
            &Client::new(),
            &root.join("media"),
            &database,
            &selection,
            &request,
            None,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(result.assets.len(), 1);
        assert_eq!(
            std::fs::read(result.assets[0].file_path.as_deref().unwrap()).unwrap(),
            png
        );
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn preserves_partial_success_in_parallel_audio_generation() {
        let (base_url, server) = mock_sequence(vec![
            MockResponse {
                method: "POST",
                path: "/v1/audio/speech",
                status: 200,
                content_type: "audio/mpeg",
                body: b"ID3mock-audio".to_vec(),
            },
            MockResponse {
                method: "POST",
                path: "/v1/audio/speech",
                status: 500,
                content_type: "application/json",
                body: br#"{"error":{"message":"one output failed"}}"#.to_vec(),
            },
        ]);
        let mut provider = provider("primary", "gpt-4o-mini-tts");
        provider.profile.base_url = base_url;
        let selection = MediaSelection {
            provider,
            model: "gpt-4o-mini-tts".to_owned(),
            protocol: ProviderProtocol::OpenaiChat,
        };
        let (root, database) = temp_storage("audio-partial");
        let result = generate_batch(
            &Client::new(),
            &root.join("media"),
            &database,
            &selection,
            &request(MediaKind::Audio, 2),
            None,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(result.assets.len(), 1);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.assets[0].mime_type.as_deref(), Some("audio/mpeg"));
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn generates_native_gemini_speech_as_browser_playable_wav() {
        let encoded = base64::engine::general_purpose::STANDARD.encode([0_u8, 0, 1, 0]);
        let body = json!({
            "candidates": [{
                "content": { "parts": [{
                    "inlineData": { "mimeType": "audio/L16;rate=24000", "data": encoded }
                }]}
            }]
        })
        .to_string()
        .into_bytes();
        let (base_url, server) = mock_sequence(vec![MockResponse {
            method: "POST",
            path: "/v1beta/models/gemini-2.5-flash-preview-tts:generateContent",
            status: 200,
            content_type: "application/json",
            body,
        }]);
        let mut provider = provider("gemini", "gemini-2.5-flash-preview-tts");
        provider.profile.base_url = base_url;
        provider.profile.protocol = ProviderProtocol::GeminiGenerateContent;
        let selection = MediaSelection {
            provider,
            model: "gemini-2.5-flash-preview-tts".to_owned(),
            protocol: ProviderProtocol::GeminiGenerateContent,
        };
        let (root, database) = temp_storage("gemini-speech");
        let result = generate_batch(
            &Client::new(),
            &root.join("media"),
            &database,
            &selection,
            &request(MediaKind::Audio, 1),
            None,
            &[],
        )
        .await
        .unwrap();
        let asset = &result.assets[0];
        assert_eq!(asset.mime_type.as_deref(), Some("audio/wav"));
        let wav = std::fs::read(asset.file_path.as_deref().unwrap()).unwrap();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn concurrent_video_refreshes_reuse_one_download_and_saved_completion() {
        let (base_url, server) = mock_sequence(vec![
            MockResponse {
                method: "POST",
                path: "/v1/videos",
                status: 200,
                content_type: "application/json",
                body: br#"{"id":"video_test","status":"queued","progress":0}"#.to_vec(),
            },
            MockResponse {
                method: "GET",
                path: "/v1/videos/video_test",
                status: 200,
                content_type: "application/json",
                body: br#"{"id":"video_test","status":"completed","progress":100}"#.to_vec(),
            },
            MockResponse {
                method: "GET",
                path: "/v1/videos/video_test/content",
                status: 200,
                content_type: "video/mp4",
                body: b"mock-mp4-content".to_vec(),
            },
        ]);
        let mut provider = provider("primary", "sora-2");
        provider.profile.base_url = base_url;
        let selection = MediaSelection {
            provider: provider.clone(),
            model: "sora-2".to_owned(),
            protocol: ProviderProtocol::OpenaiChat,
        };
        let (root, database) = temp_storage("video");
        let storage = root.join("media");
        let created = generate_batch(
            &Client::new(),
            &storage,
            &database,
            &selection,
            &request(MediaKind::Video, 1),
            Some("thread-1"),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(created.assets[0].status, MediaStatus::Queued);
        let client = Client::new();
        let refreshes = MediaRefreshes::default();
        let id = &created.assets[0].id;
        let (first, second) = tokio::join!(
            refreshes.refresh(&client, &storage, &database, &provider, id, &|_| {}),
            refreshes.refresh(&client, &storage, &database, &provider, id, &|_| {}),
        );
        let completed = first.unwrap();
        let second = second.unwrap();
        assert_eq!(completed.status, MediaStatus::Completed);
        assert_eq!(second.status, MediaStatus::Completed);
        assert_eq!(completed.file_path, second.file_path);
        assert_eq!(completed.progress, Some(100));
        assert!(Path::new(completed.file_path.as_deref().unwrap()).is_file());
        assert_eq!(
            get_asset(&database, &storage, id).unwrap().unwrap().status,
            MediaStatus::Completed
        );
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn moves_grok_video_job_from_request_id_to_downloaded_completion() {
        let (base_url, server) = mock_sequence_inspecting(
            vec![
                MockResponse {
                    method: "POST",
                    path: "/v1/videos/generations",
                    status: 200,
                    content_type: "application/json",
                    body: br#"{"request_id":"grok_video_test","status":"queued","progress":0}"#
                        .to_vec(),
                },
                MockResponse {
                    method: "GET",
                    path: "/v1/videos/grok_video_test",
                    status: 200,
                    content_type: "application/json",
                    body:
                        br#"{"request_id":"grok_video_test","status":"completed","progress":100}"#
                            .to_vec(),
                },
                MockResponse {
                    method: "GET",
                    path: "/v1/videos/grok_video_test/content",
                    status: 200,
                    content_type: "video/mp4",
                    body: b"mock-grok-mp4-content".to_vec(),
                },
            ],
            |index, request| {
                if index == 0 {
                    let request = String::from_utf8_lossy(request);
                    let body = request.split_once("\r\n\r\n").unwrap().1;
                    let value: Value = serde_json::from_str(body).unwrap();
                    assert_eq!(
                        value.get("resolution").and_then(Value::as_str),
                        Some("720p")
                    );
                    assert_eq!(
                        value.get("aspect_ratio").and_then(Value::as_str),
                        Some("16:9")
                    );
                    assert_eq!(value.get("duration").and_then(Value::as_u64), Some(8));
                }
            },
        );
        let mut provider = provider("grok", "grok-imagine-video");
        provider.profile.base_url = base_url;
        let selection = MediaSelection {
            provider: provider.clone(),
            model: "grok-imagine-video".to_owned(),
            protocol: ProviderProtocol::OpenaiChat,
        };
        let (root, database) = temp_storage("grok-video");
        let storage = root.join("media");
        let mut request = request(MediaKind::Video, 1);
        request.size = Some("1280x720".to_owned());
        request.seconds = Some(8);
        let created = generate_batch(
            &Client::new(),
            &storage,
            &database,
            &selection,
            &request,
            Some("thread-grok-video"),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(created.assets[0].status, MediaStatus::Queued);
        let completed = refresh_asset(
            &Client::new(),
            &storage,
            &database,
            &provider,
            created.assets[0].clone(),
        )
        .await
        .unwrap();
        assert_eq!(completed.status, MediaStatus::Completed);
        assert!(Path::new(completed.file_path.as_deref().unwrap()).is_file());
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn moves_native_veo_job_from_operation_to_downloaded_completion() {
        let (download_base, download_server) = mock_sequence(vec![MockResponse {
            method: "GET",
            path: "/video.mp4",
            status: 200,
            content_type: "video/mp4",
            body: b"mock-veo-content".to_vec(),
        }]);
        let completed = json!({
            "done": true,
            "response": {
                "generateVideoResponse": {
                    "generatedSamples": [{
                        "video": { "uri": format!("{download_base}/video.mp4") }
                    }]
                }
            }
        })
        .to_string()
        .into_bytes();
        let (base_url, server) = mock_sequence(vec![
            MockResponse {
                method: "POST",
                path: "/v1beta/models/veo-3.1-generate-preview:predictLongRunning",
                status: 200,
                content_type: "application/json",
                body: br#"{"name":"operations/veo-test"}"#.to_vec(),
            },
            MockResponse {
                method: "GET",
                path: "/v1beta/operations/veo-test",
                status: 200,
                content_type: "application/json",
                body: completed,
            },
        ]);
        let mut provider = provider("gemini", "veo-3.1-generate-preview");
        provider.profile.base_url = base_url;
        provider.profile.protocol = ProviderProtocol::GeminiGenerateContent;
        let selection = MediaSelection {
            provider: provider.clone(),
            model: "veo-3.1-generate-preview".to_owned(),
            protocol: ProviderProtocol::GeminiGenerateContent,
        };
        let (root, database) = temp_storage("veo-video");
        let storage = root.join("media");
        let created = generate_batch(
            &Client::new(),
            &storage,
            &database,
            &selection,
            &request(MediaKind::Video, 1),
            None,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(created.assets[0].status, MediaStatus::Queued);
        assert_eq!(
            created.assets[0].remote_id.as_deref(),
            Some("operations/veo-test")
        );
        let completed = refresh_asset(
            &Client::new(),
            &storage,
            &database,
            &provider,
            created.assets[0].clone(),
        )
        .await
        .unwrap();
        assert_eq!(completed.status, MediaStatus::Completed);
        assert_eq!(
            std::fs::read(completed.file_path.as_deref().unwrap()).unwrap(),
            b"mock-veo-content"
        );
        server.join().unwrap();
        download_server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }
    #[tokio::test]
    async fn generates_and_persists_native_minimax_images() {
        let png = b"\x89PNG\r\n\x1a\nminimax-image";
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        let (base_url, server) = mock_sequence_inspecting(vec![MockResponse {
            method: "POST", path: "/v1/image_generation", status: 200, content_type: "application/json",
            body: json!({"base_resp": {"status_code": 0}, "data": {"image_base64": [encoded]}, "metadata": {"success_count": 1, "failed_count": 0}}).to_string().into_bytes(),
        }], |_, bytes| {
            let text = String::from_utf8_lossy(bytes);
            let body: Value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(body["model"], "image-01");
            assert_eq!(body["response_format"], "base64");
            assert!(body.get("size").is_none());
        });
        let mut provider = provider("minimax", "image-01");
        provider.profile.base_url = format!("{base_url}/v1");
        let selection = MediaSelection {
            provider,
            model: "image-01".into(),
            protocol: ProviderProtocol::OpenaiChat,
        };
        let (root, database) = temp_storage("minimax-image");
        let result = generate_batch(
            &Client::new(),
            &root.join("media"),
            &database,
            &selection,
            &request(MediaKind::Image, 1),
            None,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(result.assets[0].status, MediaStatus::Completed);
        assert_eq!(
            std::fs::read(result.assets[0].file_path.as_deref().unwrap()).unwrap(),
            png
        );
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn minimax_v2_job_downloads_without_forwarding_credentials_to_cdn() {
        let (download_base, download_server) = mock_sequence_inspecting(
            vec![MockResponse {
                method: "GET",
                path: "/output.mp4",
                status: 200,
                content_type: "video/mp4",
                body: b"minimax-video-output".to_vec(),
            }],
            |_, bytes| {
                assert!(
                    !String::from_utf8_lossy(bytes)
                        .to_ascii_lowercase()
                        .contains("authorization:")
                )
            },
        );
        let (base_url, server) = mock_sequence_inspecting(vec![
            MockResponse { method: "GET", path: "/v2/query/video_generation/h3-task", status: 200, content_type: "application/json", body: br#"{"task":{"id":"h3-task","status":"running"}}"#.to_vec() },
            MockResponse { method: "GET", path: "/v2/query/video_generation/h3-task", status: 200, content_type: "application/json", body: json!({"task": {"id": "h3-task", "status": "succeeded", "content": {"url": format!("{download_base}/output.mp4")}}}).to_string().into_bytes() },
        ], |_, bytes| {
            let text = String::from_utf8_lossy(bytes);
            assert!(text.to_ascii_lowercase().contains("authorization: bearer secret"));
        });
        let mut provider = provider("minimax", "MiniMax-H3");
        provider.profile.base_url = format!("{base_url}/v1");
        let running = poll_minimax_video(&Client::new(), &provider, "h3-task")
            .await
            .unwrap();
        assert!(matches!(
            running,
            VideoPoll::Pending {
                status: MediaStatus::InProgress,
                ..
            }
        ));
        let completed = poll_minimax_video(&Client::new(), &provider, "h3-task")
            .await
            .unwrap();
        let VideoPoll::Ready(output) = completed else {
            panic!("completion output missing")
        };
        let completed = download_video_output(
            &Client::new(),
            &provider,
            "MiniMax-H3",
            "h3-task",
            &output,
            &|_| {},
        )
        .await
        .unwrap();
        assert!(matches!(completed, VideoPoll::Completed { .. }));
        server.join().unwrap();
        download_server.join().unwrap();
    }

    #[tokio::test]
    async fn minimax_gateway_jobs_use_compatible_create_poll_and_content_routes() {
        for (model, requested_resolution, resolution) in [
            ("MiniMax-H3", None, "768P"),
            ("MiniMax-H3-Max", None, "768P"),
            ("MiniMax-H3-2K", None, "2K"),
            ("MiniMax-H3-Max-768P", None, "768P"),
            ("无限制-MiniMax-H3-1080P", None, "1080P"),
            ("无限制-MiniMax-H3-1K", None, "1K"),
            ("无限制-MiniMax-H3-2K", None, "2K"),
            ("无限制-MiniMax-H3-1K", Some("768p"), "768P"),
        ] {
            let (base_url, server) = mock_sequence_inspecting(
                vec![
                    MockResponse {
                        method: "POST",
                        path: "/v1/videos",
                        status: 200,
                        content_type: "application/json",
                        body: br#"{"task_id":"mm-job","status":"queued"}"#.to_vec(),
                    },
                    MockResponse {
                        method: "GET",
                        path: "/v1/videos/mm-job",
                        status: 200,
                        content_type: "application/json",
                        body: br#"{"id":"mm-job","status":"completed"}"#.to_vec(),
                    },
                    MockResponse {
                        method: "GET",
                        path: "/v1/videos/mm-job/content",
                        status: 200,
                        content_type: "video/mp4",
                        body: b"mock-minimax-video".to_vec(),
                    },
                ],
                move |index, bytes| {
                    let text = String::from_utf8_lossy(bytes);
                    assert!(
                        text.to_ascii_lowercase()
                            .contains("authorization: bearer secret")
                    );
                    if index == 0 {
                        let body: Value =
                            serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
                        assert_eq!(body["model"], model);
                        assert!(body.get("content").is_none());
                        assert!(body["prompt"].as_str().is_some_and(|s| !s.is_empty()));
                        assert_eq!(body["first_image"], "https://cdn.test/first.png");
                        assert_eq!(body["last_image"], "https://cdn.test/last.png");
                        assert_eq!(body["ratio"], "adaptive");
                        assert_eq!(body["resolution"], resolution);
                        assert!(text.contains("application/json"));
                    }
                },
            );
            let mut provider = provider("minimax", model);
            provider.profile.base_url = format!("{base_url}/v2");
            let selection = MediaSelection {
                provider: provider.clone(),
                model: model.into(),
                protocol: ProviderProtocol::OpenaiChat,
            };
            let (root, database) = temp_storage(model);
            let mut request = request(MediaKind::Video, 1);
            request.seconds = Some(5);
            request.video_resolution = requested_resolution.map(str::to_owned);
            request.video_mode = VideoGenerationMode::FirstLast;
            request.reference_urls = vec![
                "https://cdn.test/first.png".into(),
                "https://cdn.test/last.png".into(),
            ];
            let created = generate_batch(
                &Client::new(),
                &root.join("media"),
                &database,
                &selection,
                &request,
                None,
                &[],
            )
            .await
            .unwrap();
            let completed = refresh_asset(
                &Client::new(),
                &root.join("media"),
                &database,
                &provider,
                created.assets[0].clone(),
            )
            .await
            .unwrap();
            assert_eq!(completed.status, MediaStatus::Completed);
            assert!(Path::new(completed.file_path.as_deref().unwrap()).is_file());
            server.join().unwrap();
            drop(database);
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test]
    async fn media_html_errors_report_the_endpoint_without_dumping_the_webpage() {
        let (base_url, server) = mock_sequence(vec![MockResponse {
            method: "POST",
            path: "/v2/video_generation",
            status: 200,
            content_type: "text/html",
            body: b"<!doctype html><script>window.__APP_CONFIG__={private_setting:1}</script>"
                .to_vec(),
        }]);
        let error = send_json(Client::new().post(format!("{base_url}/v2/video_generation")))
            .await
            .unwrap_err();
        assert!(error.contains("/v2/video_generation"));
        assert!(error.contains("HTML page"));
        assert!(!error.contains("APP_CONFIG"));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn video_poll_errors_remain_retryable_and_do_not_masquerade_as_queued() {
        let (base_url, server) = mock_sequence(vec![
            MockResponse { method: "GET", path: "/v1/videos/seed-task", status: 200, content_type: "application/json", body: br#"{"message":"temporarily unavailable"}"#.to_vec() },
            MockResponse { method: "GET", path: "/v1/videos/seed-task", status: 200, content_type: "application/json", body: br#"{"status":"running","error":{"message":"Video generated; settlement will retry automatically"}}"#.to_vec() },
            MockResponse { method: "GET", path: "/v1/videos/seed-task", status: 200, content_type: "application/json", body: br#"{"data":{"state":"failed","error_message":"reference image unavailable"}}"#.to_vec() },
        ]);
        let mut provider = provider("seedance", "Seedance-2.5");
        provider.profile.base_url = base_url;
        let client = Client::new();
        let first = poll_openai_video(&client, &provider, "seed-task", true).await;
        assert!(first.err().unwrap().contains("missing or unknown"));
        let retry = poll_openai_video(&client, &provider, "seed-task", true).await;
        assert!(
            matches!(retry.unwrap(), VideoPoll::Pending { error: Some(error), .. } if error.contains("settlement will retry"))
        );
        let failed = poll_openai_video(&client, &provider, "seed-task", true)
            .await
            .unwrap();
        assert!(
            matches!(failed, VideoPoll::Failed { error } if error == "reference image unavailable")
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn seedance_compatible_job_uses_task_id_and_content_download() {
        let (base_url, server) = mock_sequence_inspecting(
            vec![
                MockResponse {
                    method: "POST",
                    path: "/v1/videos",
                    status: 200,
                    content_type: "application/json",
                    body: br#"{"task_id":"seedance-task","status":"queued"}"#.to_vec(),
                },
                MockResponse {
                    method: "GET",
                    path: "/v1/videos/seedance-task",
                    status: 200,
                    content_type: "application/json",
                    body: br#"{"data":{"id":"seedance-task","state":" completed "}}"#.to_vec(),
                },
                MockResponse {
                    method: "GET",
                    path: "/v1/videos/seedance-task/content",
                    status: 200,
                    content_type: "video/mp4",
                    body: b"seedance-video-output".to_vec(),
                },
            ],
            |index, bytes| {
                if index == 0 {
                    let text = String::from_utf8_lossy(bytes);
                    assert!(text.contains("application/json"));
                    let body: Value =
                        serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
                    assert_eq!(body["duration"], 30);
                    assert_eq!(body["first_image"], "https://cdn.test/first.png");
                    assert_eq!(body["last_image"], "https://cdn.test/last.png");
                }
            },
        );
        let mut provider = provider("seedance", "Seedance-2.5");
        provider.profile.base_url = format!("{base_url}/v1");
        let selection = MediaSelection {
            provider: provider.clone(),
            model: "Seedance-2.5".into(),
            protocol: ProviderProtocol::OpenaiChat,
        };
        let (root, database) = temp_storage("seedance-video");
        let storage = root.join("media");
        let mut request = request(MediaKind::Video, 1);
        request.seconds = Some(30);
        request.video_mode = VideoGenerationMode::FirstLast;
        request.reference_urls = vec![
            "https://cdn.test/first.png".into(),
            "https://cdn.test/last.png".into(),
        ];
        let created = generate_batch(
            &Client::new(),
            &storage,
            &database,
            &selection,
            &request,
            None,
            &[],
        )
        .await
        .unwrap();
        let completed = refresh_asset(
            &Client::new(),
            &storage,
            &database,
            &provider,
            created.assets[0].clone(),
        )
        .await
        .unwrap();
        assert_eq!(completed.status, MediaStatus::Completed);
        assert!(Path::new(completed.file_path.as_deref().unwrap()).is_file());
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn seedance_uploads_local_frames_once_before_parallel_generation() {
        let (base_url, server) = mock_sequence_inspecting(vec![
            MockResponse { method: "POST", path: "/v1/media/references", status: 201, content_type: "application/json", body: br#"{"id":"ref-first","url":"https://public.test/media/references/ref-first","expires_at":99999999}"#.to_vec() },
            MockResponse { method: "POST", path: "/v1/media/references", status: 201, content_type: "application/json", body: br#"{"id":"ref-last","url":"https://public.test/media/references/ref-last","expires_at":99999999}"#.to_vec() },
            MockResponse { method: "POST", path: "/v1/videos", status: 200, content_type: "application/json", body: br#"{"task_id":"seedance-1"}"#.to_vec() },
            MockResponse { method: "POST", path: "/v1/videos", status: 200, content_type: "application/json", body: br#"{"task_id":"seedance-2"}"#.to_vec() },
        ], |index, bytes| {
            let text = String::from_utf8_lossy(bytes);
            assert!(text.to_ascii_lowercase().contains("authorization: bearer secret"));
            if index < 2 {
                assert!(text.contains("multipart/form-data"));
                assert!(text.contains("name=\"file\""));
            } else {
                let body: Value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(body["first_image"], "https://public.test/media/references/ref-first");
                assert_eq!(body["last_image"], "https://public.test/media/references/ref-last");
                assert!(!text.contains("data:image"));
            }
        });
        let mut provider = provider("seedance", "Seedance-2");
        provider.profile.base_url = format!("{base_url}/v1");
        let selection = MediaSelection {
            provider,
            model: "Seedance-2".into(),
            protocol: ProviderProtocol::OpenaiChat,
        };
        let (root, database) = temp_storage("seedance-uploads");
        let mut request = request(MediaKind::Video, 2);
        request.video_mode = VideoGenerationMode::FirstLast;
        let references = vec![
            ManagedReference {
                file_name: "first.png".into(),
                mime_type: "image/png".into(),
                bytes: b"first-image".to_vec(),
                kind: AttachmentKind::Image,
            },
            ManagedReference {
                file_name: "last.png".into(),
                mime_type: "image/png".into(),
                bytes: b"last-image".to_vec(),
                kind: AttachmentKind::Image,
            },
        ];
        let result = generate_batch(
            &Client::new(),
            &root.join("media"),
            &database,
            &selection,
            &request,
            None,
            &references,
        )
        .await
        .unwrap();
        assert_eq!(result.assets.len(), 2);
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn video_studio_imports_and_uploads_video_and_audio_before_json_submission() {
        for model in ["happywan", "Seedance-2", "MiniMax-H3"] {
            let (base_url, server) = mock_sequence_inspecting(
                vec![
                    MockResponse {
                        method: "POST",
                        path: "/v1/media/references",
                        status: 201,
                        content_type: "application/json",
                        body: br#"{"url":"https://cdn.test/pan.mp4"}"#.to_vec(),
                    },
                    MockResponse {
                        method: "POST",
                        path: "/v1/media/references",
                        status: 201,
                        content_type: "application/json",
                        body: br#"{"url":"https://cdn.test/beat.wav"}"#.to_vec(),
                    },
                    MockResponse {
                        method: "POST",
                        path: "/v1/videos",
                        status: 200,
                        content_type: "application/json",
                        body: br#"{"task_id":"mixed-1"}"#.to_vec(),
                    },
                ],
                move |index, bytes| {
                    let text = String::from_utf8_lossy(bytes);
                    if index < 2 {
                        assert!(text.contains("multipart/form-data"));
                        assert!(text.contains(model));
                        assert!(text.contains(if index == 0 { "video/mp4" } else { "audio/wav" }));
                    } else {
                        assert!(text.contains("application/json"));
                        let body: Value =
                            serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
                        assert_eq!(body["model"], model);
                        assert_eq!(body["referenceVideos"], json!(["https://cdn.test/pan.mp4"]));
                        assert_eq!(
                            body["referenceAudios"],
                            json!(["https://cdn.test/beat.wav"])
                        );
                        assert!(body.get("referenceImages").is_none());
                    }
                },
            );
            let mut provider = provider("gateway", model);
            provider.profile.base_url = format!("{base_url}/v1");
            let selection = MediaSelection {
                provider,
                model: model.into(),
                protocol: ProviderProtocol::OpenaiChat,
            };
            let (root, database) = temp_storage("mixed-uploads");
            let mut request = request(MediaKind::Video, 1);
            request.video_mode = VideoGenerationMode::Reference;
            let storage = root.join("attachments");
            let mut references = vec![];
            for (name, data) in [
                (
                    "pan.mp4",
                    &b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2"[..],
                ),
                ("beat.wav", &b"RIFF\x24\x00\x00\x00WAVEfmt "[..]),
            ] {
                let path = root.join(name);
                std::fs::write(&path, data).unwrap();
                let file = crate::attachment::import_media_reference(&storage, &path).unwrap();
                references
                    .push(crate::attachment::read_managed_reference(&storage, &file.id).unwrap());
            }
            let result = generate_batch(
                &Client::new(),
                &root.join("media"),
                &database,
                &selection,
                &request,
                None,
                &references,
            )
            .await
            .unwrap();
            assert_eq!(result.assets.len(), 1);
            server.join().unwrap();
            drop(database);
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test]
    async fn failed_reference_upload_never_submits_a_video_job() {
        let (base_url, server) = mock_sequence(vec![MockResponse {
            method: "POST",
            path: "/v1/media/references",
            status: 400,
            content_type: "application/json",
            body: br#"{"error":{"message":"public HTTPS URL is not configured"}}"#.to_vec(),
        }]);
        let mut provider = provider("minimax", "MiniMax-H3");
        provider.profile.base_url = base_url;
        let selection = MediaSelection {
            provider,
            model: "MiniMax-H3".into(),
            protocol: ProviderProtocol::OpenaiChat,
        };
        let (root, database) = temp_storage("failed-upload");
        let mut request = request(MediaKind::Video, 1);
        request.video_mode = VideoGenerationMode::Image;
        let references = [ManagedReference {
            file_name: "first.png".into(),
            mime_type: "image/png".into(),
            bytes: b"first-image".to_vec(),
            kind: AttachmentKind::Image,
        }];
        let error = generate_batch(
            &Client::new(),
            &root.join("media"),
            &database,
            &selection,
            &request,
            None,
            &references,
        )
        .await
        .err()
        .unwrap();
        assert!(error.contains("Could not upload"));
        assert!(error.contains("public HTTPS URL is not configured"));
        server.join().unwrap();
        drop(database);
        let _ = std::fs::remove_dir_all(root);
    }
    #[tokio::test]
    async fn minimax_gateway_downloads_only_its_task_bound_relative_content_with_auth() {
        let (base_url, server) = mock_sequence_inspecting(vec![
            MockResponse { method: "GET", path: "/v2/query/video_generation/mm-relay", status: 200, content_type: "application/json", body: br#"{"task":{"id":"mm-relay","status":"succeeded","content":{"url":"/v1/videos/mm-relay/content"}}}"#.to_vec() },
            MockResponse { method: "GET", path: "/v1/videos/mm-relay/content", status: 200, content_type: "video/mp4", body: b"relay-video-output".to_vec() },
        ], |_, bytes| assert!(String::from_utf8_lossy(bytes).to_ascii_lowercase().contains("authorization: bearer secret")));
        let mut provider = provider("minimax", "MiniMax-H3");
        provider.profile.base_url = format!("{base_url}/v1");
        let result = poll_minimax_video(&Client::new(), &provider, "mm-relay")
            .await
            .unwrap();
        let VideoPoll::Ready(output) = result else {
            panic!("completion output missing")
        };
        let result = download_video_output(
            &Client::new(),
            &provider,
            "MiniMax-H3",
            "mm-relay",
            &output,
            &|_| {},
        )
        .await
        .unwrap();
        assert!(matches!(result, VideoPoll::Completed { .. }));
        server.join().unwrap();
    }
    #[test]
    fn media_recommendation_covers_each_native_platform_and_available_fallbacks() {
        let model = |id: &str, profile: &str| {
            let (kind, rank) = classify_media_model(id).into_iter().next().unwrap();
            MediaModelInfo {
                id: id.into(),
                profile_id: profile.into(),
                profile_name: profile.into(),
                protocol: ProviderProtocol::OpenaiChat,
                kind,
                rank,
                recommended: false,
            }
        };
        let mut models = vec![
            model("gpt-image-2.5-sunburst", "openai"),
            model("image-01-live", "minimax"),
            model("image-01", "minimax"),
            model("sora-2", "openai"),
            model("MiniMax-H3-Max", "minimax"),
            model("MiniMax-H3", "minimax"),
            model("Seedance-2", "seedance"),
            model("Seedance-2.5", "seedance"),
        ];
        mark_recommended_models(&mut models, "minimax");
        let recommended: Vec<_> = models
            .iter()
            .filter(|model| model.recommended)
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(
            recommended,
            vec![
                "gpt-image-2.5-sunburst",
                "image-01",
                "sora-2",
                "MiniMax-H3",
                "Seedance-2.5"
            ]
        );
        models.retain(|model| {
            !matches!(
                model.id.as_str(),
                "image-01" | "MiniMax-H3" | "Seedance-2.5"
            )
        });
        mark_recommended_models(&mut models, "minimax");
        for fallback in ["image-01-live", "MiniMax-H3-Max", "Seedance-2"] {
            assert!(
                models
                    .iter()
                    .find(|model| model.id == fallback)
                    .unwrap()
                    .recommended
            );
        }
        let original_count = models.len();
        mark_recommended_models(&mut models, "unavailable-profile");
        assert_eq!(
            models.len(),
            original_count,
            "recommendation must never invent a model"
        );
    }

    #[tokio::test]
    async fn media_catalog_keeps_custom_names_and_their_routes() {
        let ids = [
            ("无限制-MiniMax-H3-1080P", MediaKind::Video),
            ("无限制-MiniMax-H3-1K", MediaKind::Video),
            ("无限制-MiniMax-H3-2K", MediaKind::Video),
            ("优惠-Seedance-2.5-720P", MediaKind::Video),
            ("seedance/Seedance-2.5", MediaKind::Video),
            ("magi-2.0", MediaKind::Video),
            ("MiniMax-H3-2K", MediaKind::Video),
            ("MiniMax-H3-Max-2K", MediaKind::Video),
            ("Seedance-2.5-custom", MediaKind::Video),
            ("image-01-live-2K", MediaKind::Image),
            ("grok-imagine-2K", MediaKind::Image),
            ("grok-imagine-video-1.5-2K", MediaKind::Video),
            ("image-to-video-generation", MediaKind::Video),
            ("Image2Pro", MediaKind::Image),
            ("provider/CustomIMAGE-HD", MediaKind::Image),
            ("品牌image旗舰", MediaKind::Image),
            ("image-010-2K", MediaKind::Image),
            ("Seedream-4.0", MediaKind::Image),
            ("provider/SEEDREAM-HD", MediaKind::Image),
            ("doubao-seedream-4-0-250828", MediaKind::Image),
            ("品牌sEeDrEaM旗舰", MediaKind::Image),
            ("Seedream-video-generation", MediaKind::Video),
            ("NovelAI", MediaKind::Image),
            ("provider/NOVELAI-HD", MediaKind::Image),
            ("novelai-v4", MediaKind::Image),
            ("品牌nOvElAi旗舰", MediaKind::Image),
            ("NovelAI-video-generation", MediaKind::Video),
        ];
        let (base_url, server) = mock_sequence_inspecting(
            vec![MockResponse {
                method: "GET",
                path: "/v1/models",
                status: 200,
                content_type: "application/json",
                body:
                    json!({"data": ids.iter().map(|(id, _)| json!({"id": id})).collect::<Vec<_>>()})
                        .to_string()
                        .into_bytes(),
            }],
            |_, _| {},
        );
        let mut provider = provider("relay", "MiniMax-H3");
        provider.profile.base_url = base_url;
        let catalog = discover_catalog(&Client::new(), &[provider.clone()], "relay").await;
        assert!(catalog.errors.is_empty());
        assert_eq!(catalog.models.len(), ids.len());
        for (id, expected) in ids {
            let model = catalog.models.iter().find(|model| model.id == id).unwrap();
            assert_eq!(model.kind, expected);
            let mut request = request(expected, 1);
            request.profile_id = Some(provider.profile.id.clone());
            request.model = Some(id.into());
            let selections =
                selection_candidates(std::slice::from_ref(&provider), &catalog, &request);
            assert_eq!(selections.len(), 1);
            assert_eq!(selections[0].model, id);
        }
        for id in [
            "MiniMax-H30-2K",
            "Seedance-20-2K",
            "gpt-6-2K",
            "imagine",
            "provider/CustomIMAGINE-HD",
        ] {
            assert!(classify_media_model(id).is_empty(), "{id}");
        }
        assert!(!is_minimax_image_model("image-010-2K"));
        assert_eq!(
            video_rank("minimax-h3-max-2k"),
            video_rank("minimax-h3-max")
        );
        assert_eq!(
            video_rank("seedance-2.5-custom"),
            video_rank("seedance-2.5")
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn media_catalog_never_injects_a_configured_model_missing_from_discovery() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                let mut bytes = [0u8; 4096];
                let read = socket.read(&mut bytes).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&bytes[..read]);
            }
            assert!(String::from_utf8_lossy(&request).starts_with("GET /v1/models "));
            let body = r#"{"data":[{"id":"image-01-live"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).unwrap();
        });
        let mut provider = provider("minimax", "image-01");
        provider.profile.base_url = format!("http://{address}/v1");
        let catalog = discover_catalog(&Client::new(), &[provider], "minimax").await;
        assert!(catalog.errors.is_empty());
        assert_eq!(catalog.models.len(), 1);
        assert_eq!(catalog.models[0].id, "image-01-live");
        assert!(catalog.models[0].recommended);
        server.join().unwrap();
    }
}
