//! MiniMax's native media protocol and the common Seedance video relay contract.
use super::*;

#[derive(Clone, Copy)]
struct XiaoKVideoLimits {
    min_seconds: u32,
    max_seconds: u32,
    max_prompt_characters: usize,
    resolutions: &'static [&'static str],
    images: usize,
    videos: usize,
    audios: usize,
}

fn xiaok_video_limits(model: &str) -> Option<XiaoKVideoLimits> {
    let base = native_model_base_id(model);
    let (min_seconds, max_seconds, max_prompt_characters, resolutions, images, videos, audios) =
        match base.as_str() {
            "jimeng-sd-2.0" => (4, 15, 4000, &["480p", "720p", "1080p", "4k"][..], 9, 3, 3),
            "jimeng-sd-2.5" => (
                4,
                30,
                15000,
                &["480p", "720p", "1080p", "4k"][..],
                30,
                10,
                10,
            ),
            "jimeng-sd-2.5-flash" => (4, 30, 15000, &["480p", "720p"][..], 10, 5, 5),
            "jimeng-sd-2.6" => (4, 30, 15000, &["720p", "1080p", "4k"][..], 30, 10, 10),
            "jimeng-sd-2.6-flash" => (4, 30, 15000, &["720p", "1080p"][..], 10, 5, 5),
            "seedance-2.5-nsfw" => (4, 30, 15000, &["720p", "1080p"][..], 30, 10, 10),
            "seedance-2.0-nsfw" => (4, 15, 7000, &["720p", "1080p"][..], 9, 3, 3),
            "seedance-2.0-fast-nsfw" | "seedance-2.0-mini-nsfw" => {
                (4, 15, 7000, &["720p"][..], 9, 3, 3)
            }
            "happywan" => (4, 45, 20000, &["480p", "720p", "1080p"][..], 50, 10, 10),
            _ => return None,
        };
    Some(XiaoKVideoLimits {
        min_seconds,
        max_seconds,
        max_prompt_characters,
        resolutions,
        images,
        videos,
        audios,
    })
}

fn jimeng_display_model_base(display: &str) -> Option<String> {
    let model = display.strip_prefix("即梦-")?;
    let model = model.strip_prefix("seedance-").unwrap_or(model);
    let model = model.strip_suffix("-video").unwrap_or(model);
    let (version, variant) = model
        .strip_suffix("-flash")
        .map(|version| (version, "-flash"))
        .unwrap_or((model, ""));
    let mut version_parts = version.split('.');
    let major = version_parts.next()?;
    let minor = version_parts.next()?;
    if major.is_empty()
        || minor.is_empty()
        || !major.bytes().all(|byte| byte.is_ascii_digit())
        || !minor.bytes().all(|byte| byte.is_ascii_digit())
        || version_parts.next().is_some()
        || (variant == "-flash" && version == "2.0")
    {
        return None;
    }
    Some(format!("jimeng-sd-{version}{variant}"))
}

// Longest known variant wins. Only capability checks use this base ID;
// catalog entries, requests, and saved assets retain the complete alias.
pub(super) fn native_model_base_id(model: &str) -> String {
    let id = model
        .trim()
        .trim_start_matches("models/")
        .to_ascii_lowercase()
        .replace("seedance2", "seedance-2")
        .replace("seedance-2-0-", "seedance-2.0-")
        .replace("seedance-2-5-", "seedance-2.5-");
    // Display names choose the request format. Keep the public ID on the wire.
    let display = id.rsplit('/').next().unwrap_or(&id).trim();
    if let Some(base) = jimeng_display_model_base(display) {
        return base;
    }
    if is_jimeng_video_model_id(display) {
        return display.to_owned();
    }
    if display == "magi-2.0" || display.starts_with("magi-2.0-") || display.starts_with("magi-2.0_")
    {
        return "magi-2.0".to_owned();
    }
    [
        "jimeng-sd-2.6-flash",
        "jimeng-sd-2.5-flash",
        "jimeng-sd-2.6",
        "jimeng-sd-2.5",
        "jimeng-sd-2.0",
        "seedance-2.0-fast-nsfw",
        "seedance-2.0-mini-nsfw",
        "seedance-2.5-nsfw",
        "seedance-2.0-nsfw",
        "happywan",
        "minimax-h3-max",
        "minimax-h3",
        "seedance-2.5",
        "seedance-2.0",
        "seedance-2",
        "image-01-live",
        "image-01",
    ]
    .into_iter()
    .find(|base| {
        if base.starts_with("image-") {
            return id == *base
                || id
                    .strip_prefix(base)
                    .is_some_and(|suffix| suffix.starts_with('-'));
        }
        id.match_indices(*base).any(|(start, _)| {
            let before = id[..start].chars().next_back();
            let after = id[start + base.len()..].chars().next();
            before.is_none_or(|ch| !ch.is_ascii_alphanumeric())
                && after.is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '.')
        })
    })
    .unwrap_or(&id)
    .to_owned()
}

pub(super) fn is_minimax_image_model(model: &str) -> bool {
    matches!(
        native_model_base_id(model).as_str(),
        "image-01" | "image-01-live"
    )
}

pub(super) fn is_minimax_video_model(model: &str) -> bool {
    matches!(
        native_model_base_id(model).as_str(),
        "minimax-h3" | "minimax-h3-max"
    )
}

pub(super) fn is_seedance_video_model(model: &str) -> bool {
    let id = native_model_base_id(model);
    matches!(id.as_str(), "seedance-2" | "seedance-2.0" | "seedance-2.5")
        || id == "magi-2.0"
        || id.starts_with("magi-2.0-")
        || (id.starts_with("jimeng-sd-") && is_jimeng_video_model_id(&id))
        || xiaok_video_limits(model).is_some()
}

fn is_jimeng_video_model_id(id: &str) -> bool {
    let Some(version) = id.strip_prefix("jimeng-sd-") else {
        return false;
    };
    let mut segments = version.split('-');
    let Some(number) = segments.next() else {
        return false;
    };
    if !segments.all(|segment| {
        !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_alphanumeric())
    }) {
        return false;
    }
    let mut parts = number.split('.');
    let Some(major) = parts.next() else {
        return false;
    };
    let Some(minor) = parts.next() else {
        return false;
    };
    !major.is_empty()
        && !minor.is_empty()
        && major.bytes().all(|byte| byte.is_ascii_digit())
        && minor.bytes().all(|byte| byte.is_ascii_digit())
        && parts.next().is_none()
}

fn is_generic_xiaok_video_model(model: &str) -> bool {
    let id = native_model_base_id(model);
    (id.starts_with("jimeng-sd-")
        && is_jimeng_video_model_id(&id)
        && xiaok_video_limits(model).is_none())
        || id == "magi-2.0"
        || id.starts_with("magi-2.0-")
}

fn model_video_resolution(model: &str) -> Option<String> {
    let id = model.trim().to_ascii_lowercase();
    if id == "seedance-2.0-933" {
        return Some("auto".to_owned());
    }
    if matches!(
        id.as_str(),
        "doubao-seedance-2-0-260128"
            | "doubao-seedance-2-0-fast-260128"
            | "doubao-seedance-2-0-mini-260615"
            | "doubao-seedance-2-5-260628"
            | "seedance-2.5-m"
            | "seedance-2.5-n"
    ) {
        return Some("720p".to_owned());
    }
    let (prefix, tier) = id.rsplit_once(['-', '_', '/'])?;
    (!prefix.is_empty()
        && matches!(
            tier,
            "480p" | "720p" | "768p" | "1080p" | "1k" | "2k" | "4k"
        ))
    .then(|| tier.to_owned())
}

fn native_video_resolution(model: &str, request: &MediaGenerationRequest) -> String {
    request
        .video_resolution
        .as_deref()
        .map(str::to_ascii_lowercase)
        .or_else(|| model_video_resolution(model))
        .unwrap_or_else(|| {
            if is_generic_xiaok_video_model(model)
                || xiaok_video_limits(model).is_some()
                || native_model_base_id(model).starts_with("magi-2.0")
            {
                "720p"
            } else if is_seedance_video_model(model) {
                "480p"
            } else {
                "768p"
            }
            .to_owned()
        })
}

pub(super) fn native_endpoint(base_url: &str, path: &str) -> Result<reqwest::Url, String> {
    let mut base =
        reqwest::Url::parse(base_url).map_err(|_| "Invalid media Base URL".to_owned())?;
    let current = base.path().trim_end_matches('/');
    let prefix = current
        .strip_suffix("/v1")
        .or_else(|| current.strip_suffix("/v2"))
        .unwrap_or(current)
        .to_owned();
    base.set_path(&prefix);
    agent::endpoint(base.as_str(), path)
}

pub(super) fn validate_public_reference_url(value: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(value)
        .map_err(|_| "Reference images require a public HTTPS URL".to_owned())?;
    let host = parsed.host_str().unwrap_or("").trim_matches(['[', ']']);
    let private_ip = host.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
        std::net::IpAddr::V4(ip) => {
            ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_multicast()
        }
        std::net::IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_multicast()
                || ip.to_ipv4_mapped().is_some()
        }
    });
    if parsed.scheme() != "https"
        || host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || !host.contains('.')
        || private_ip
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || value.len() > 4096
    {
        return Err("Reference images require a public HTTPS URL without credentials or fragments; local, data, and private-network URLs cannot be used by this relay".to_owned());
    }
    Ok(())
}

pub(super) fn validate_native_video_request(
    model: &str,
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
) -> Result<(), String> {
    validate_video_references(request, references)?;
    let id = native_model_base_id(model);
    let seedance = is_seedance_video_model(model);
    let generic_xiaok = is_generic_xiaok_video_model(model);
    let max = id.ends_with("-max");
    let version_25 = id.ends_with("2.5");
    let seconds = request.seconds.unwrap_or(5);
    let xiaok = xiaok_video_limits(model);
    let max_prompt_characters = xiaok
        .map(|limits| limits.max_prompt_characters)
        .unwrap_or(7000);
    if !generic_xiaok && request.prompt.chars().count() > max_prompt_characters {
        return Err(format!(
            "This video model supports prompts up to {max_prompt_characters} characters"
        ));
    }
    let min_seconds = xiaok
        .map(|limits| limits.min_seconds)
        .unwrap_or(if max { 5 } else { 4 });
    let max_seconds = xiaok
        .map(|limits| limits.max_seconds)
        .unwrap_or(if version_25 { 30 } else { 15 });
    let supports_edit_extend = matches!(id.as_str(), "happywan" | "seedance-2.5-nsfw");
    let supports_smart_duration = matches!(
        id.as_str(),
        "happywan"
            | "seedance-2.5-nsfw"
            | "seedance-2.0-nsfw"
            | "seedance-2.0-fast-nsfw"
            | "seedance-2.0-mini-nsfw"
    );
    if request.video_smart_duration && !supports_smart_duration {
        return Err(format!("{model} does not support smart duration"));
    }
    let task_type = request
        .video_task_type
        .as_deref()
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();
    if !(matches!(task_type.as_str(), "auto" | "reference")
        || supports_edit_extend && matches!(task_type.as_str(), "edit" | "extend"))
    {
        return Err(format!(
            "{model} does not support video task type {task_type}"
        ));
    }
    let source_video = matches!(task_type.as_str(), "edit" | "extend");
    let magi = id == "magi-2.0";
    if magi
        && (request.video_mode != VideoGenerationMode::Text
            || !references.is_empty()
            || !request.reference_urls.is_empty()
            || !request.reference_video_urls.is_empty()
            || !request.reference_audio_urls.is_empty())
    {
        return Err("Magi 2.0 reference-media capabilities are not documented".to_owned());
    }
    if !generic_xiaok
        && task_type != "edit"
        && !request.video_smart_duration
        && !(min_seconds..=max_seconds).contains(&seconds)
    {
        return Err(format!(
            "{model} duration must be {min_seconds}–{max_seconds} seconds"
        ));
    }
    let resolution = native_video_resolution(model, request);
    let supported = if generic_xiaok {
        true
    } else if let Some(limits) = xiaok {
        limits.resolutions.contains(&resolution.as_str())
    } else if seedance {
        matches!(resolution.as_str(), "480p" | "720p" | "1080p")
            || (resolution == "auto" && model.eq_ignore_ascii_case("seedance-2.0-933"))
            || (!version_25 && resolution == "4k")
    } else if max {
        matches!(resolution.as_str(), "480p" | "768p")
    } else {
        matches!(
            resolution.as_str(),
            "720p" | "768p" | "1080p" | "1k" | "2k" | "4k"
        )
    };
    if !supported {
        return Err(format!("{model} does not support resolution {resolution}"));
    }
    let ratio = request.video_aspect_ratio.as_deref().unwrap_or("16:9");
    if generic_xiaok
        && (request.video_mode != VideoGenerationMode::Text
            || !references.is_empty()
            || !request.reference_urls.is_empty()
            || !request.reference_video_urls.is_empty()
            || !request.reference_audio_urls.is_empty())
    {
        return Err(
            "Reference-media capabilities for this XiaoK model are not documented".to_owned(),
        );
    }
    if generic_xiaok && seconds == 0 {
        return Err("Video duration must be a positive number of seconds".to_owned());
    }
    if !matches!(
        ratio,
        "21:9" | "16:9" | "4:3" | "1:1" | "3:4" | "9:16" | "adaptive"
    ) || (ratio == "adaptive"
        && !source_video
        && !id.ends_with("-nsfw")
        && id != "happywan"
        && !matches!(
            request.video_mode,
            VideoGenerationMode::Image | VideoGenerationMode::FirstLast
        ))
    {
        return Err("Unsupported video aspect ratio for this generation mode".to_owned());
    }
    if request.video_mode == VideoGenerationMode::Video
        || (max && request.video_mode == VideoGenerationMode::Reference)
    {
        return Err(format!(
            "{model} does not support the selected reference mode"
        ));
    }
    let count = |kind| references.iter().filter(|r| r.kind == kind).count();
    let image_count = count(AttachmentKind::Image) + request.reference_urls.len();
    let video_count = count(AttachmentKind::Video) + request.reference_video_urls.len();
    let audio_count = count(AttachmentKind::Audio) + request.reference_audio_urls.len();
    if request.video_smart_duration && id == "happywan" && video_count == 0 {
        return Err("HappyWan smart duration requires a reference video".to_owned());
    }
    if source_video && (video_count == 0 || request.video_mode != VideoGenerationMode::Reference) {
        return Err(format!(
            "{model} {task_type} mode requires a video reference"
        ));
    }
    if video_count + audio_count > 0
        && (request.video_mode != VideoGenerationMode::Reference
            || !(seedance || is_minimax_video_model(model)))
    {
        return Err("Video and audio require a supported mixed reference mode".to_owned());
    }
    for reference in references {
        let limit = match reference.kind {
            AttachmentKind::Image if xiaok.is_none() => 20,
            AttachmentKind::Image if id == "happywan" || id.starts_with("jimeng-sd-2.6") => 30,
            AttachmentKind::Image => 50,
            AttachmentKind::Video if id == "jimeng-sd-2.0" => 50,
            AttachmentKind::Video => 200,
            AttachmentKind::Audio => 15,
            _ => return Err("Unsupported media reference".to_owned()),
        };
        if reference.bytes.len() > limit * 1024 * 1024 {
            return Err(format!(
                "{model} {} references may be at most {limit} MiB",
                reference.mime_type
            ));
        }
    }
    if request
        .reference_video_urls
        .iter()
        .chain(&request.reference_audio_urls)
        .any(|url| validate_public_reference_url(url).is_err())
    {
        return Err("Video and audio references require public HTTPS URLs".to_owned());
    }
    if request.video_mode == VideoGenerationMode::Reference {
        if let Some(limits) = xiaok {
            if image_count > limits.images
                || video_count > limits.videos
                || audio_count > limits.audios
            {
                return Err(format!(
                    "{model} exceeds its image, video or audio reference limit"
                ));
            }
            if id == "jimeng-sd-2.0" && audio_count > 0 && image_count == 0 {
                return Err("Jimeng SD 2.0 audio requires an ordinary reference image".to_owned());
            }
            if matches!(
                id.as_str(),
                "seedance-2.0-nsfw"
                    | "seedance-2.0-fast-nsfw"
                    | "seedance-2.0-mini-nsfw"
                    | "happywan"
            ) && audio_count > 0
                && image_count == 0
                && video_count == 0
            {
                return Err(format!(
                    "{model} audio references require at least one image or video reference"
                ));
            }
        } else {
            let (images, media, total) = if version_25 { (30, 10, 50) } else { (9, 3, 12) };
            if image_count > images
                || video_count > media
                || audio_count > media
                || image_count + video_count + audio_count > total
            {
                return Err(format!(
                    "{model} exceeds its image, video, audio or total reference limit"
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn uses_direct_minimax_media(provider: &MediaProvider) -> bool {
    reqwest::Url::parse(&provider.profile.base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .is_some_and(|host| {
            matches!(
                host.as_str(),
                "api.minimax.cn" | "api.minimaxi.com" | "api.minimax.io"
            )
        })
}

/// Publish local media once before starting parallel jobs. The API's reference
/// endpoint returns expiring public URLs that compatible upstreams can fetch.
pub(super) async fn upload_video_references(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    references: &[ManagedReference],
) -> Result<Vec<String>, String> {
    for reference in references {
        let limit = match reference.mime_type.as_str() {
            "image/png" | "image/jpeg" | "image/webp" | "image/gif" => 50,
            "video/mp4" | "video/quicktime" => 200,
            "audio/mpeg" | "audio/wav" | "audio/mp4" | "audio/aac" | "audio/flac" | "audio/ogg" => {
                15
            }
            _ => return Err("Unsupported video reference format".to_owned()),
        };
        if reference.bytes.len() > limit * 1024 * 1024 {
            return Err(format!("Video reference exceeds {limit} MiB"));
        }
    }
    let endpoint = native_endpoint(&provider.profile.base_url, "/v1/media/references")?;
    let mut urls = Vec::with_capacity(references.len());
    for reference in references {
        let part = Part::bytes(reference.bytes.clone())
            .file_name(reference.file_name.clone())
            .mime_str(&reference.mime_type)
            .map_err(|error| format!("Invalid reference MIME: {error}"))?;
        let value = send_json(bearer_auth_if_present(client.post(endpoint.clone()), provider).multipart(Form::new().text("model", model.to_owned()).part("file", part))).await
            .map_err(|error| format!("Could not upload the video reference to this connection: {error}. Use a LevelUpAPI connection with media uploads enabled, or enter a public HTTPS media URL."))?;
        let url = value
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| "The reference upload returned no public URL".to_owned())?;
        validate_public_reference_url(url)?;
        urls.push(url.to_owned());
    }
    Ok(urls)
}

pub(super) fn native_video_body(
    model: &str,
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
) -> Result<Value, String> {
    validate_native_video_request(model, request, references)?;
    let mut urls = request.reference_urls.clone();
    let mut video_urls = request.reference_video_urls.clone();
    let mut audio_urls = request.reference_audio_urls.clone();
    // The direct MiniMax connection uses inline media. Gateway uploads already have URLs.
    for reference in references {
        let list = match reference.kind {
            AttachmentKind::Image => &mut urls,
            AttachmentKind::Video => &mut video_urls,
            AttachmentKind::Audio => &mut audio_urls,
            _ => return Err("Unsupported media reference".to_owned()),
        };
        list.push(reference_data_url(reference));
    }
    let frame_mode = matches!(
        request.video_mode,
        VideoGenerationMode::Image | VideoGenerationMode::FirstLast
    );
    let is_xiaok_model = xiaok_video_limits(model).is_some();
    let prompt = if is_xiaok_model {
        request.prompt.trim().to_owned()
    } else {
        numbered_reference_prompt(
            request.prompt.trim(),
            urls.len(),
            request.video_mode == VideoGenerationMode::FirstLast,
        )
    };
    let max_prompt_characters = xiaok_video_limits(model)
        .map(|limits| limits.max_prompt_characters)
        .unwrap_or(7000);
    if prompt.chars().count() > max_prompt_characters {
        return Err(
            format!("The video prompt including reference order must contain at most {max_prompt_characters} characters")
                .to_owned(),
        );
    }
    if is_minimax_video_model(model) {
        let mut content = vec![json!({"type": "text", "text": prompt})];
        content.extend(urls.iter().enumerate().map(|(index, url)| json!({
            "type": "image_url", "image_url": {"url": url},
            "role": if frame_mode { if index == 0 { "first_frame" } else { "last_frame" } } else { "reference_image" }
        })));
        content.extend(video_urls.iter().map(|url| {
            json!({
                "type": "video_url", "video_url": {"url": url}, "role": "reference_video"
            })
        }));
        content.extend(audio_urls.iter().map(|url| {
            json!({
                "type": "audio_url", "audio_url": {"url": url}, "role": "reference_audio"
            })
        }));
        Ok(
            json!({"model": model, "content": content, "duration": request.seconds.unwrap_or(5),
            "resolution": native_video_resolution(model, request).to_ascii_uppercase(),
            "ratio": if frame_mode { "adaptive" } else { request.video_aspect_ratio.as_deref().unwrap_or("16:9") }}),
        )
    } else {
        if !references.is_empty() {
            return Err(
                "Seedance local references must be uploaded before video generation".to_owned(),
            );
        }
        let duration: i64 =
            if request.video_smart_duration || request.video_task_type.as_deref() == Some("edit") {
                -1
            } else {
                i64::from(request.seconds.unwrap_or(5))
            };
        let mut body = json!({"model": model, "prompt": prompt, "duration": duration,
            "resolution": native_video_resolution(model, request)});
        // Anyu normalizes historical Auto to an omitted ratio for frame inputs.
        if !frame_mode {
            body["ratio"] = json!(request.video_aspect_ratio.as_deref().unwrap_or("16:9"));
        }
        if frame_mode {
            body["first_image"] = json!(urls[0]);
            if urls.len() == 2 {
                body["last_image"] = json!(urls[1]);
            }
        } else if !urls.is_empty() {
            body["referenceImages"] = json!(urls);
        }
        if !frame_mode && !request.reference_video_urls.is_empty() {
            body["referenceVideos"] = json!(video_urls);
        }
        if !frame_mode && !request.reference_audio_urls.is_empty() {
            body["referenceAudios"] = json!(audio_urls);
        }
        if is_xiaok_model
            && matches!(
                native_model_base_id(model).as_str(),
                "happywan" | "seedance-2.5-nsfw"
            )
            && let Some(task_type) = request
                .video_task_type
                .as_deref()
                .filter(|value| !value.is_empty())
        {
            body["omni_reference_task_type"] = json!(task_type);
            if task_type == "edit" {
                body["duration"] = json!(-1);
            }
            if matches!(task_type, "edit" | "extend") {
                body["ratio"] = json!("adaptive");
            }
        }
        Ok(body)
    }
}

pub(super) async fn create_native_video(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
) -> Result<RemoteVideoJob, String> {
    let direct_minimax = is_minimax_video_model(model) && uses_direct_minimax_media(provider);
    if direct_minimax
        && native_model_base_id(model) == "minimax-h3"
        && !matches!(
            native_video_resolution(model, request).as_str(),
            "768p" | "2k"
        )
    {
        return Err("720p, 1080p, 1K and 4K H3 require a compatible relay connection".to_owned());
    }
    let mut body = native_video_body(model, request, references)?;
    if is_minimax_video_model(model) && !direct_minimax {
        // Gateways expose the same compatible contract used by the web studio.
        // Native content/role fields belong only to MiniMax's direct API.
        let content = body["content"].as_array().unwrap();
        let prompt = content[0]["text"].clone();
        let urls = &request.reference_urls;
        body.as_object_mut().unwrap().remove("content");
        body["prompt"] = prompt;
        if matches!(
            request.video_mode,
            VideoGenerationMode::Image | VideoGenerationMode::FirstLast
        ) {
            body["first_image"] = json!(urls[0]);
            if urls.len() == 2 {
                body["last_image"] = json!(urls[1]);
            }
        } else {
            if !urls.is_empty() {
                body["referenceImages"] = json!(urls);
            }
            if !request.reference_video_urls.is_empty() {
                body["referenceVideos"] = json!(request.reference_video_urls);
            }
            if !request.reference_audio_urls.is_empty() {
                body["referenceAudios"] = json!(request.reference_audio_urls);
            }
        }
    }
    if is_minimax_video_model(model)
        && serde_json::to_vec(&body)
            .map_err(|error| format!("Could not encode MiniMax video request: {error}"))?
            .len()
            > 64 * 1024 * 1024
    {
        return Err("MiniMax video requests may total at most 64 MiB including encoded references; use smaller images or public HTTPS URLs".to_owned());
    }
    let path = if direct_minimax {
        "/v2/video_generation"
    } else {
        "/v1/videos"
    };
    let value = send_json(
        bearer_auth_if_present(
            client.post(native_endpoint(&provider.profile.base_url, path)?),
            provider,
        )
        .json(&body),
    )
    .await?;
    check_minimax_error(&value)?;
    let mut job = compatible_video_job(&value)?;
    if direct_minimax && job.status == MediaStatus::Completed {
        let url = video_task_payload(&value)
            .pointer("/content/url")
            .and_then(Value::as_str)
            .ok_or_else(|| "MiniMax succeeded without a video URL".to_owned())?;
        job.output = Some(MediaVideoOutput::MiniMax {
            url: url.to_owned(),
        });
    }
    Ok(job)
}

pub(super) async fn poll_minimax_video(
    client: &Client,
    provider: &MediaProvider,
    id: &str,
) -> Result<VideoPoll, String> {
    validate_remote_id(id)?;
    let url = native_endpoint(
        &provider.profile.base_url,
        &format!("/v2/query/video_generation/{id}"),
    )?;
    let value = send_json(bearer_auth_if_present(
        video_status_request(client.get(url)),
        provider,
    ))
    .await?;
    check_minimax_error(&value)?;
    let task = value
        .get("task")
        .ok_or_else(|| "MiniMax returned no task object".to_owned())?;
    let status = task
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| "MiniMax returned no task status".to_owned())?;
    match status {
        "queued" | "running" => Ok(VideoPoll::Pending {
            status: if status == "queued" {
                MediaStatus::Queued
            } else {
                MediaStatus::InProgress
            },
            progress: parse_progress(task),
            gateway_status: task
                .get("gateway_status")
                .and_then(Value::as_str)
                .map(str::to_owned),
            error: None,
        }),
        "failed" | "cancelled" => Ok(VideoPoll::Failed {
            error: provider_message(task).unwrap_or_else(|| format!("MiniMax video task {status}")),
        }),
        "succeeded" => {
            let url = task
                .pointer("/content/url")
                .and_then(Value::as_str)
                .ok_or_else(|| "MiniMax succeeded without a video URL".to_owned())?;
            Ok(VideoPoll::Ready(MediaVideoOutput::MiniMax {
                url: url.to_owned(),
            }))
        }
        _ => Err(format!("Unknown MiniMax video task status: {status}")),
    }
}

fn check_minimax_error(value: &Value) -> Result<(), String> {
    if let Some(code) = value
        .pointer("/base_resp/status_code")
        .and_then(Value::as_i64)
        .filter(|code| *code != 0)
    {
        return Err(format!(
            "MiniMax error {code}: {}",
            value
                .pointer("/base_resp/status_msg")
                .and_then(Value::as_str)
                .unwrap_or("Media generation failed")
        ));
    }
    Ok(())
}

fn minimax_image_body(
    model: &str,
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
    mask: Option<&ManagedReference>,
) -> Result<Value, String> {
    if mask.is_some() {
        return Err(
            "MiniMax images support character references, not explicit edit masks".to_owned(),
        );
    }
    let prompt = image_reference_prompt(request, references.len());
    if prompt.chars().count() > 1500 {
        return Err("MiniMax image prompts must contain at most 1,500 characters".to_owned());
    }
    let mut body =
        json!({"model": model, "prompt": prompt, "n": request.count, "response_format": "base64"});
    if let Some(size) = request.size.as_deref().filter(|size| *size != "auto") {
        if let Some((width, height)) = size.split_once('x') {
            let width = width
                .parse::<u32>()
                .map_err(|_| "Invalid MiniMax image width")?;
            let height = height
                .parse::<u32>()
                .map_err(|_| "Invalid MiniMax image height")?;
            if native_model_base_id(model) == "image-01-live"
                || !(512..=2048).contains(&width)
                || !(512..=2048).contains(&height)
                || width % 8 != 0
                || height % 8 != 0
            {
                return Err("MiniMax custom image dimensions require image-01, 512–2048 pixels, in multiples of 8".to_owned());
            }
            body["width"] = json!(width);
            body["height"] = json!(height);
        } else {
            if !matches!(
                size,
                "1:1" | "16:9" | "4:3" | "3:2" | "2:3" | "3:4" | "9:16" | "21:9"
            ) || (size == "21:9" && native_model_base_id(model) == "image-01-live")
            {
                return Err("Unsupported MiniMax image aspect ratio".to_owned());
            }
            body["aspect_ratio"] = json!(size);
        }
    }
    if !references.is_empty() {
        if references.iter().any(|image| {
            image.bytes.len() >= 10 * 1024 * 1024
                || !matches!(image.mime_type.as_str(), "image/jpeg" | "image/png")
        }) {
            return Err(
                "MiniMax character references require JPEG or PNG images smaller than 10 MB"
                    .to_owned(),
            );
        }
        body["subject_reference"] = json!(
            references
                .iter()
                .map(|image| json!({"type": "character", "image_file": reference_data_url(image)}))
                .collect::<Vec<_>>()
        );
    }
    Ok(body)
}

pub(super) async fn call_minimax_image(
    client: &Client,
    provider: &MediaProvider,
    model: &str,
    request: &MediaGenerationRequest,
    references: &[ManagedReference],
    mask: Option<&ManagedReference>,
) -> Result<Vec<GeneratedBlob>, String> {
    let body = minimax_image_body(model, request, references, mask)?;
    let url = native_endpoint(&provider.profile.base_url, "/v1/image_generation")?;
    let value = send_json(bearer_auth_if_present(client.post(url), provider).json(&body)).await?;
    resolve_image_sources(client, minimax_image_sources(&value)?).await
}

fn minimax_image_sources(value: &Value) -> Result<Vec<BlobSource>, String> {
    check_minimax_error(value)?;
    let mut sources = Vec::new();
    for (field, encoded) in [("image_base64", true), ("image_urls", false)] {
        if let Some(items) = value
            .pointer(&format!("/data/{field}"))
            .and_then(Value::as_array)
        {
            sources.extend(
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|item| !item.is_empty())
                    .map(|item| BlobSource {
                        base64: if encoded && !item.starts_with("data:") {
                            Some(item.to_owned())
                        } else {
                            None
                        },
                        url: if !encoded || item.starts_with("data:") {
                            Some(item.to_owned())
                        } else {
                            None
                        },
                        mime_type: None,
                        revised_prompt: None,
                    }),
            );
            if !sources.is_empty() {
                break;
            }
        }
    }
    if sources.is_empty() {
        return Err("MiniMax returned no successful images".to_owned());
    }
    Ok(sources)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctmoai_seedance_aliases_keep_the_wire_id_and_version_limits() {
        for (model, family, seconds, count) in [
            ("doubao-seedance-2-0-260128", "seedance-2.0", 15, 9),
            ("doubao-seedance-2-0-fast-260128", "seedance-2.0", 15, 9),
            ("doubao-seedance-2-0-mini-260615", "seedance-2.0", 15, 9),
            ("doubao-seedance-2-5-260628", "seedance-2.5", 30, 30),
            ("seedance-2.0-933", "seedance-2.0", 15, 9),
            ("seedance-2.5-m", "seedance-2.5", 30, 30),
            ("seedance-2.5-n", "seedance-2.5", 30, 30),
        ] {
            let mut req = request(model);
            req.seconds = Some(seconds);
            req.video_mode = VideoGenerationMode::Reference;
            req.reference_urls = (0..count)
                .map(|i| format!("https://cdn.test/{i}.png"))
                .collect();
            assert_eq!(native_model_base_id(model), family);
            let body = native_video_body(model, &req, &[]).unwrap();
            assert_eq!(body["model"], model);
            assert_eq!(body["duration"], seconds);
            assert_eq!(
                body["resolution"],
                if model == "seedance-2.0-933" {
                    "auto"
                } else {
                    "720p"
                }
            );
            assert_eq!(body["referenceImages"], json!(req.reference_urls));
        }
    }

    #[test]
    fn prefixed_video_aliases_default_to_suffix_but_allow_explicit_resolution() {
        for tier in ["1080P", "1K", "2K"] {
            let model = format!("无限制-MiniMax-H3-{tier}");
            assert!(is_minimax_video_model(&model));
            let mut request = request(&model);
            let body = native_video_body(&model, &request, &[]).unwrap();
            assert_eq!(body["model"], model);
            assert_eq!(body["resolution"], tier);
            request.video_resolution = Some("768p".into());
            let body = native_video_body(&model, &request, &[]).unwrap();
            assert_eq!(body["model"], model);
            assert_eq!(body["resolution"], "768P");
        }
        assert!(is_seedance_video_model("优惠-Seedance-2.5-720P"));
        assert_eq!(
            native_model_base_id("seedance2.5-stable-480p"),
            "seedance-2.5"
        );
        let cf = request("minimax-h3-comic-cf-4k");
        assert!(native_video_body("minimax-h3-comic-cf-4k", &cf, &[]).is_ok());
        for model in [
            "MiniMax-H30",
            "notminimax-h3",
            "Seedance-20",
            "Seedance-2.6",
        ] {
            assert!(!is_minimax_video_model(model));
            assert!(!is_seedance_video_model(model));
        }
    }

    #[test]
    fn suffixed_models_preserve_ids_and_base_validation() {
        let mut seedance = request("Seedance-2.5-custom");
        seedance.seconds = Some(30);
        seedance.video_mode = VideoGenerationMode::Reference;
        seedance.reference_urls = (0..30)
            .map(|i| format!("https://cdn.test/{i}.png"))
            .collect();
        let body = native_video_body("Seedance-2.5-custom", &seedance, &[]).unwrap();
        assert_eq!(body["model"], "Seedance-2.5-custom");
        assert_eq!(body["duration"], 30);
        assert_eq!(body["referenceImages"].as_array().unwrap().len(), 30);
        assert!(native_video_body("Seedance-2-custom", &seedance, &[]).is_err());
        seedance.video_resolution = Some("1080p".into());
        let body = native_video_body("Seedance-2.5-custom", &seedance, &[]).unwrap();
        assert_eq!(body["model"], "Seedance-2.5-custom");
        assert_eq!(body["resolution"], "1080p");
        seedance.video_resolution = Some("4K".into());
        assert!(native_video_body("Seedance-2.5-custom", &seedance, &[]).is_err());

        let mut h3 = request("MiniMax-H3-2K");
        h3.video_resolution = Some("2K".into());
        let body = native_video_body("MiniMax-H3-2K", &h3, &[]).unwrap();
        assert_eq!(body["model"], "MiniMax-H3-2K");
        assert!(native_video_body("MiniMax-H3-Max-2K", &h3, &[]).is_err());
        h3.video_resolution = Some("768p".into());
        h3.video_mode = VideoGenerationMode::Reference;
        h3.reference_urls = vec!["https://cdn.test/image.png".into()];
        assert!(native_video_body("MiniMax-H3-Max-custom", &h3, &[]).is_err());

        let mut image = request("image-01-live-custom");
        image.size = Some("1024x1024".into());
        assert!(minimax_image_body("image-01-live-custom", &image, &[], None).is_err());
        image.size = Some("1:1".into());
        assert_eq!(
            minimax_image_body("image-01-live-custom", &image, &[], None).unwrap()["model"],
            "image-01-live-custom"
        );
    }

    fn request(model: &str) -> MediaGenerationRequest {
        serde_json::from_value(json!({"kind": "video", "model": model, "prompt": "A slow camera pan", "count": 1, "seconds": 10})).unwrap()
    }

    #[test]
    fn seedance_display_ids_use_native_json_and_retain_the_public_name() {
        for (model, family) in [
            ("即梦-2.5-Video", "jimeng-sd-2.5"),
            ("即梦-2.5-Flash-Video", "jimeng-sd-2.5-flash"),
            ("即梦-Seedance-2.6", "jimeng-sd-2.6"),
            ("即梦-Seedance-2.6-Flash", "jimeng-sd-2.6-flash"),
            ("即梦-Seedance-2.6-Flash-Video", "jimeng-sd-2.6-flash"),
            ("HappyWan-Video", "happywan"),
            ("Magi-2.0-Video", "magi-2.0"),
            ("xiaok/即梦-2.6-FLASH-VIDEO", "jimeng-sd-2.6-flash"),
            ("xiaok/Magi-2.0-Video", "magi-2.0"),
        ] {
            assert_eq!(native_model_base_id(model), family);
            assert!(is_seedance_video_model(model));
            let mut req = request(model);
            req.seconds = Some(5);
            req.video_resolution = Some("720p".into());
            let body = native_video_body(model, &req, &[]).unwrap();
            assert_eq!(body["model"], model);
            assert_eq!(body["duration"], 5);
            assert_eq!(body["resolution"], "720p");
            req.video_mode = VideoGenerationMode::Reference;
            req.reference_video_urls = vec!["https://cdn.test/pan.mp4".into()];
            req.reference_audio_urls = vec!["https://cdn.test/beat.wav".into()];
            if family == "magi-2.0" {
                assert!(native_video_body(model, &req, &[]).is_err());
            } else {
                let body = native_video_body(model, &req, &[]).unwrap();
                assert_eq!(body["referenceVideos"], json!(req.reference_video_urls));
                assert_eq!(body["referenceAudios"], json!(req.reference_audio_urls));
            }
        }
        assert!(!is_seedance_video_model("即梦-2.5.0-Video"));
        assert!(!is_seedance_video_model("即梦-2.0-Flash-Video"));
    }

    #[test]
    fn jimeng_family_names_discover_future_models_without_guessing_capabilities() {
        for (model, expected_base) in [
            ("即梦-Seedance-2.7", "jimeng-sd-2.7"),
            ("即梦-Seedance-2.7-Flash", "jimeng-sd-2.7-flash"),
            ("xiaok/jimeng-sd-2.7", "jimeng-sd-2.7"),
            ("xiaok/jimeng-sd-2.7-turbo", "jimeng-sd-2.7-turbo"),
        ] {
            assert_eq!(native_model_base_id(model), expected_base);
            assert!(is_seedance_video_model(model));
            assert!(is_generic_xiaok_video_model(model));
            assert_eq!(classify_media_model(model)[0].0, MediaKind::Video);
            let mut req = request(model);
            req.seconds = Some(20);
            let body = native_video_body(model, &req, &[]).unwrap();
            assert_eq!(body["model"], model);
            assert_eq!(body["duration"], 20);
            assert_eq!(body["resolution"], "720p");

            req.video_mode = VideoGenerationMode::Reference;
            req.reference_urls = vec!["https://cdn.test/reference.png".into()];
            assert!(
                native_video_body(model, &req, &[])
                    .unwrap_err()
                    .contains("capabilities for this XiaoK model are not documented")
            );
        }
        for model in [
            "jimeng-sd-2.x",
            "jimeng-sd-2.7-",
            "not-jimeng-sd-2.7",
            "即梦-Seedance-2.7-preview",
        ] {
            assert!(!is_seedance_video_model(model), "{model}");
        }
    }

    #[test]
    fn xiaok_reference_payload_preserves_model_and_kind_order() {
        let mut req = request("happywan");
        req.video_mode = VideoGenerationMode::Reference;
        req.reference_video_urls = vec![
            "https://cdn.test/a.mp4".into(),
            "https://cdn.test/b.mov".into(),
        ];
        req.reference_audio_urls = vec!["https://cdn.test/a.mp3".into()];
        req.video_task_type = Some("edit".into());
        req.seconds = None;
        let body = native_video_body("happywan", &req, &[]).unwrap();
        assert_eq!(body["model"], "happywan");
        assert_eq!(body["referenceVideos"], json!(req.reference_video_urls));
        assert_eq!(body["referenceAudios"], json!(req.reference_audio_urls));
        assert_eq!(body["duration"], -1);
        assert_eq!(body["ratio"], "adaptive");
        assert!(native_video_body("jimeng-sd-2.6", &req, &[]).is_err());
        req.video_task_type = Some("extend".into());
        req.seconds = Some(8);
        assert_eq!(
            native_video_body("seedance-2.5-nsfw", &req, &[]).unwrap()["duration"],
            8
        );
        req.video_task_type = None;
        assert!(native_video_body("jimeng-sd-2.0", &req, &[]).is_err());
        req.reference_video_urls.clear();
        assert!(native_video_body("seedance-2.5-nsfw", &req, &[]).is_ok());
        assert!(native_video_body("happywan", &req, &[]).is_err());
        assert!(native_video_body("Seedance-2.5", &req, &[]).is_ok());
    }

    #[test]
    fn gateway_video_families_keep_media_kinds_and_combined_limits() {
        let mut req = request("Seedance-2");
        req.video_mode = VideoGenerationMode::Reference;
        req.reference_video_urls = vec!["https://cdn.test/motion.mp4".into()];
        req.reference_audio_urls = vec!["https://cdn.test/beat.wav".into()];
        for model in [
            "Seedance-2",
            "Seedance-2.5",
            "doubao-seedance-2-5-260628",
            "xiaok/happywan",
        ] {
            let body = native_video_body(model, &req, &[]).unwrap();
            assert_eq!(body["model"], model);
            assert_eq!(body["referenceVideos"], json!(req.reference_video_urls));
            assert_eq!(body["referenceAudios"], json!(req.reference_audio_urls));
        }
        let body = native_video_body("MiniMax-H3", &req, &[]).unwrap();
        assert_eq!(
            body["content"][1]["video_url"]["url"],
            req.reference_video_urls[0]
        );
        assert_eq!(
            body["content"][2]["audio_url"]["url"],
            req.reference_audio_urls[0]
        );
        assert!(native_video_body("MiniMax-H3-Max", &req, &[]).is_err());
        req.reference_urls = vec!["https://cdn.test/a.png".into(); 9];
        req.reference_video_urls = vec!["https://cdn.test/motion.mp4".into(); 3];
        assert!(native_video_body("Seedance-2", &req, &[]).is_err());
        assert!(native_video_body("Seedance-2.5", &req, &[]).is_ok());
    }

    #[test]
    fn magi_20_uses_seedance_text_video_json_without_assuming_reference_support() {
        let req = request("magi-2.0");
        let body = native_video_body("magi-2.0", &req, &[]).unwrap();
        assert_eq!(body["model"], "magi-2.0");
        assert_eq!(body["duration"], 10);
        assert_eq!(body["resolution"], "720p");

        let mut with_reference = req;
        with_reference.video_mode = VideoGenerationMode::Reference;
        with_reference.reference_video_urls = vec!["https://cdn.test/video.mp4".into()];
        assert!(native_video_body("magi-2.0", &with_reference, &[]).is_err());
    }

    #[test]
    fn xiaok_smart_duration_is_model_limited_and_keeps_reference_requirements() {
        let mut req = request("seedance-2.0-fast-nsfw");
        req.video_smart_duration = true;
        let body = native_video_body("seedance-2.0-fast-nsfw", &req, &[]).unwrap();
        assert_eq!(body["duration"], -1);
        assert!(validate_native_video_request("seedance-2.0-fast-nsfw", &req, &[]).is_ok());

        let mut req = request("happywan");
        req.video_smart_duration = true;
        assert!(validate_native_video_request("happywan", &req, &[]).is_err());
        req.video_mode = VideoGenerationMode::Reference;
        req.reference_video_urls = vec!["https://cdn.test/source.mp4".into()];
        assert!(validate_native_video_request("happywan", &req, &[]).is_ok());

        let mut req = request("jimeng-sd-2.0");
        req.video_smart_duration = true;
        assert!(validate_native_video_request("jimeng-sd-2.0", &req, &[]).is_err());
    }

    #[test]
    fn native_versions_are_siblings_and_preserve_gateway_prefixes() {
        assert_eq!(
            native_endpoint("https://gateway.test/proxy/v1", "/v2/video_generation")
                .unwrap()
                .as_str(),
            "https://gateway.test/proxy/v2/video_generation"
        );
        assert_eq!(
            native_endpoint("https://api.minimax.cn/v2/", "/v1/image_generation")
                .unwrap()
                .as_str(),
            "https://api.minimax.cn/v1/image_generation"
        );
    }

    #[test]
    fn h3_first_last_frames_preserve_roles_and_force_adaptive_ratio() {
        let mut request = request("MiniMax-H3");
        request.video_mode = VideoGenerationMode::FirstLast;
        request.reference_urls = vec![
            "https://cdn.test/first.png".into(),
            "https://cdn.test/last.png".into(),
        ];
        request.video_resolution = Some("2K".into());
        let body = native_video_body("MiniMax-H3", &request, &[]).unwrap();
        assert_eq!(body["content"][1]["role"], "first_frame");
        assert_eq!(body["content"][2]["role"], "last_frame");
        assert_eq!(
            body["content"][2]["image_url"]["url"],
            "https://cdn.test/last.png"
        );
        assert_eq!(body["ratio"], "adaptive");
        assert_eq!(body["duration"], 10);
        assert!(body.get("prompt").is_none());
        assert!(
            body["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Image 1 / 图 1 is the first frame")
        );
        request.reference_urls.swap(0, 1);
        let swapped = native_video_body("MiniMax-H3", &request, &[]).unwrap();
        assert_eq!(
            swapped["content"][1]["image_url"]["url"],
            "https://cdn.test/last.png"
        );
        assert_eq!(swapped["content"][1]["role"], "first_frame");
        assert_eq!(swapped["content"][2]["role"], "last_frame");
        request.seconds = Some(30);
        assert!(native_video_body("MiniMax-H3", &request, &[]).is_err());
        request.seconds = Some(10);
        assert!(native_video_body("MiniMax-H3-Max", &request, &[]).is_err());
    }

    #[test]
    fn seedance_25_allows_30_seconds_and_uses_compatible_frame_fields() {
        let mut request = request("Seedance-2.5");
        request.seconds = Some(30);
        request.video_mode = VideoGenerationMode::FirstLast;
        request.reference_urls = vec![
            "https://cdn.test/first.png".into(),
            "https://cdn.test/last.png".into(),
        ];
        let body = native_video_body("Seedance-2.5", &request, &[]).unwrap();
        assert_eq!(body["first_image"], "https://cdn.test/first.png");
        assert_eq!(body["last_image"], "https://cdn.test/last.png");
        assert!(body.get("ratio").is_none());
        assert!(body.get("images").is_none());
        assert!(
            body["prompt"]
                .as_str()
                .unwrap()
                .contains("Image 2 / 图 2 is the last frame")
        );
        request.reference_urls.swap(0, 1);
        let swapped = native_video_body("Seedance-2.5", &request, &[]).unwrap();
        assert_eq!(swapped["first_image"], "https://cdn.test/last.png");
        assert_eq!(swapped["last_image"], "https://cdn.test/first.png");
        assert!(native_video_body("Seedance-2", &request, &[]).is_err());
        request.video_resolution = Some("1080p".into());
        assert_eq!(
            native_video_body("Seedance-2.5", &request, &[]).unwrap()["resolution"],
            "1080p"
        );
        request.seconds = Some(15);
        assert!(native_video_body("Seedance-2", &request, &[]).is_ok());
    }

    #[test]
    fn video_reference_limits_follow_model_and_reject_unfetchable_urls() {
        let mut request = request("Seedance-2.5");
        request.video_mode = VideoGenerationMode::Reference;
        request.reference_urls = (0..30)
            .map(|index| format!("https://cdn.test/{index}.png"))
            .collect();
        assert_eq!(
            native_video_body("Seedance-2.5", &request, &[]).unwrap()["referenceImages"]
                .as_array()
                .unwrap()
                .len(),
            30
        );
        assert!(native_video_body("Seedance-2", &request, &[]).is_err());
        request.reference_urls.truncate(9);
        assert!(native_video_body("MiniMax-H3", &request, &[]).is_ok());
        assert!(native_video_body("MiniMax-H3-Max", &request, &[]).is_err());
        for url in [
            "data:image/png;base64,abcd",
            "http://cdn.test/image.png",
            "https://127.0.0.1/a",
            "https://10.1.2.3/a",
            "https://localhost/a",
            "https://[::1]/a",
            "https://user:password@cdn.test/a",
            "https://cdn.test/a#fragment",
        ] {
            assert!(
                validate_public_reference_url(url).is_err(),
                "accepted {url}"
            );
        }
    }

    #[test]
    fn minimax_image_errors_are_checked_before_returned_images() {
        assert!(minimax_image_sources(&json!({"base_resp": {"status_code": 1008, "status_msg": "insufficient balance"}, "data": {"image_urls": ["https://cdn.test/old.png"]}})).is_err());
        assert!(minimax_image_sources(&json!({"base_resp": {"status_code": 0}, "metadata": {"success_count": 0, "failed_count": 1}, "data": {"image_urls": []}})).is_err());
        let sources = minimax_image_sources(&json!({"base_resp": {"status_code": 0}, "data": {"image_base64": ["YWJj", "data:image/png;base64,YWJj"]}})).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].base64.as_deref(), Some("YWJj"));
        assert!(sources[1].url.as_deref().unwrap().starts_with("data:"));
    }

    #[test]
    fn minimax_image_dimensions_and_character_references_use_native_fields() {
        let mut request = request("image-01");
        request.kind = MediaKind::Image;
        request.size = Some("2048x1152".into());
        let reference = ManagedReference {
            file_name: "portrait.png".into(),
            mime_type: "image/png".into(),
            bytes: vec![1, 2, 3],
            kind: AttachmentKind::Image,
        };
        let body = minimax_image_body("image-01", &request, std::slice::from_ref(&reference), None)
            .unwrap();
        assert_eq!(body["width"], 2048);
        assert_eq!(body["height"], 1152);
        assert_eq!(body["response_format"], "base64");
        assert_eq!(body["subject_reference"][0]["type"], "character");
        assert!(body.get("size").is_none());
        let mut other = reference.clone();
        other.bytes = vec![4, 5, 6];
        let ordered = minimax_image_body(
            "image-01",
            &request,
            &[other.clone(), reference.clone()],
            None,
        )
        .unwrap();
        assert!(
            ordered["prompt"]
                .as_str()
                .unwrap()
                .contains("Reference image order: 2 images")
        );
        assert_eq!(
            ordered["subject_reference"][0]["image_file"],
            reference_data_url(&other)
        );
        assert_eq!(
            ordered["subject_reference"][1]["image_file"],
            reference_data_url(&reference)
        );
        assert!(minimax_image_body("image-01-live", &request, &[], None).is_err());
        assert!(minimax_image_body("image-01", &request, &[], Some(&reference)).is_err());
    }
}
