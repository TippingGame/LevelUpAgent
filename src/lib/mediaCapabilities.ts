import type { MediaModelInfo, VideoGenerationMode } from "./types";

export interface ImageDimensionOption {
  value: string;
  ratio: string;
  experimental?: boolean;
}

export const IMAGE_DIMENSION_OPTIONS: ImageDimensionOption[] = [
  { value: "1024x1024", ratio: "1:1" },
  { value: "1536x1024", ratio: "3:2" },
  { value: "1024x1536", ratio: "2:3" },
  { value: "2048x1152", ratio: "16:9" },
  { value: "1152x2048", ratio: "9:16" },
  { value: "2048x2048", ratio: "1:1", experimental: true },
  { value: "3840x2160", ratio: "16:9", experimental: true },
  { value: "2160x3840", ratio: "9:16", experimental: true },
];
export const IMAGE_RATIO_OPTIONS = ["1:1", "16:9", "9:16", "4:3", "3:4", "3:2", "2:3", "21:9", "9:21"];
export const VIDEO_SIZE_OPTIONS = ["1280x720", "720x1280", "16:9", "9:16"];

export const xiaokVideoOptions: Record<string, { minSeconds: number; maxSeconds: number; maxPromptCharacters: number; resolutions: string[]; images: number; videos: number; audios: number; audioRequiresImage: boolean; audioRequiresImageVideo: boolean; editExtend: boolean; smartDuration: boolean; smartDurationNeedsVideoRef: boolean }> = {
  "jimeng-sd-2.0": { minSeconds: 4, maxSeconds: 15, maxPromptCharacters: 4000, resolutions: ["480p", "720p", "1080p", "4K"], images: 9, videos: 3, audios: 3, audioRequiresImage: true, audioRequiresImageVideo: false, editExtend: false, smartDuration: false, smartDurationNeedsVideoRef: false },
  "jimeng-sd-2.5": { minSeconds: 4, maxSeconds: 30, maxPromptCharacters: 15000, resolutions: ["480p", "720p", "1080p", "4K"], images: 30, videos: 10, audios: 10, audioRequiresImage: false, audioRequiresImageVideo: false, editExtend: false, smartDuration: false, smartDurationNeedsVideoRef: false },
  "jimeng-sd-2.5-flash": { minSeconds: 4, maxSeconds: 30, maxPromptCharacters: 15000, resolutions: ["480p", "720p"], images: 10, videos: 5, audios: 5, audioRequiresImage: false, audioRequiresImageVideo: false, editExtend: false, smartDuration: false, smartDurationNeedsVideoRef: false },
  "jimeng-sd-2.6": { minSeconds: 4, maxSeconds: 30, maxPromptCharacters: 15000, resolutions: ["720p", "1080p", "4K"], images: 30, videos: 10, audios: 10, audioRequiresImage: false, audioRequiresImageVideo: false, editExtend: false, smartDuration: false, smartDurationNeedsVideoRef: false },
  "jimeng-sd-2.6-flash": { minSeconds: 4, maxSeconds: 30, maxPromptCharacters: 15000, resolutions: ["720p", "1080p"], images: 10, videos: 5, audios: 5, audioRequiresImage: false, audioRequiresImageVideo: false, editExtend: false, smartDuration: false, smartDurationNeedsVideoRef: false },
  "seedance-2.5-nsfw": { minSeconds: 4, maxSeconds: 30, maxPromptCharacters: 15000, resolutions: ["720p", "1080p"], images: 30, videos: 10, audios: 10, audioRequiresImage: false, audioRequiresImageVideo: false, editExtend: true, smartDuration: true, smartDurationNeedsVideoRef: false },
  "seedance-2.0-nsfw": { minSeconds: 4, maxSeconds: 15, maxPromptCharacters: 7000, resolutions: ["720p", "1080p"], images: 9, videos: 3, audios: 3, audioRequiresImage: false, audioRequiresImageVideo: true, editExtend: false, smartDuration: true, smartDurationNeedsVideoRef: false },
  "seedance-2.0-fast-nsfw": { minSeconds: 4, maxSeconds: 15, maxPromptCharacters: 7000, resolutions: ["720p"], images: 9, videos: 3, audios: 3, audioRequiresImage: false, audioRequiresImageVideo: true, editExtend: false, smartDuration: true, smartDurationNeedsVideoRef: false },
  "seedance-2.0-mini-nsfw": { minSeconds: 4, maxSeconds: 15, maxPromptCharacters: 7000, resolutions: ["720p"], images: 9, videos: 3, audios: 3, audioRequiresImage: false, audioRequiresImageVideo: true, editExtend: false, smartDuration: true, smartDurationNeedsVideoRef: false },
  happywan: { minSeconds: 4, maxSeconds: 45, maxPromptCharacters: 20000, resolutions: ["480p", "720p", "1080p"], images: 50, videos: 10, audios: 10, audioRequiresImage: false, audioRequiresImageVideo: true, editExtend: true, smartDuration: true, smartDurationNeedsVideoRef: true },
};

const xiaokModelNames = Object.keys(xiaokVideoOptions).sort((left, right) => right.length - left.length);

// Resolve controls only. Keep the public model ID in requests and saved selections.
function xiaokModelBaseId(model: string) {
  const parts = model.trim().toLowerCase().split("/").map((part) => part.trim());
  const display = parts[parts.length - 1].match(/^即梦-(?:seedance-)?(\d+\.\d+)(-flash)?(-video)?$/);
  if (display && !(display[2] && display[1] === "2.0")) return `jimeng-sd-${display[1]}${display[2] ?? ""}`;
  const known = xiaokModelNames.find((name) => parts.some((part) =>
    part === name || part.startsWith(`${name}-`) || part.startsWith(`${name}_`),
  ));
  if (known) return known;
  return parts.find((part) => /^jimeng-sd-\d+\.\d+(?:-[a-z0-9]+)*$/.test(part)) ?? "";
}

export function videoReferenceFileLimits(model: string) {
  const id = xiaokModelBaseId(model);
  return {
    image: !id ? 20 : id === "happywan" || id.startsWith("jimeng-sd-2.6") ? 30 : 50,
    video: id === "jimeng-sd-2.0" ? 50 : 200,
    audio: 15,
  };
}

// Resolve capabilities only; requests and saved selections keep the full model ID.
export function mediaModelBaseId(model: string) {
  const id = model.trim().replace(/^models\//i, "").toLowerCase();
  const xiaok = xiaokModelBaseId(id);
  if (xiaok) return xiaok;
  const video = id.match(/(?:^|[^a-z0-9])(minimax-h3(?:-max)?|seedance-?2(?:[.-][05])?)(?=$|[^a-z0-9.])/i)?.[1]?.replace(/2-([05])$/, "2.$1");
  return video?.replace(/^seedance2/, "seedance-2") ?? ["image-01-live", "image-01"]
    .find((base) => id === base || id.startsWith(`${base}-`)) ?? id;
}

export function selectStudioMediaModel(models: MediaModelInfo[], savedKey?: string) {
  return models.find((model) => `${model.profileId}::${model.id}` === savedKey)
    ?? models[0];
}

export function sortStudioMediaModels(models: MediaModelInfo[]) {
  return [...models].sort((left, right) =>
    left.id.localeCompare(right.id, "en", { numeric: true, sensitivity: "base" })
    || left.profileName.localeCompare(right.profileName, "zh-CN", { numeric: true })
    || left.profileId.localeCompare(right.profileId, "en"),
  );
}

export function mediaModelSupportsExplicitImageMask(
  model: Pick<MediaModelInfo, "id" | "protocol">,
) {
  const id = model.id.trim().replace(/^models\//i, "").toLocaleLowerCase();
  const grokImage = (id === "grok-imagine" || id.startsWith("grok-imagine-"))
    && !id.startsWith("grok-imagine-video");
  return model.protocol !== "gemini_generate_content" && !grokImage && !isMiniMaxImageModel(id);
}

export function isMiniMaxImageModel(id: string) {
  return ["image-01", "image-01-live"].includes(mediaModelBaseId(id));
}

export function imageModelCapabilities(model: string) {
  const id = mediaModelBaseId(model);
  const minimax = isMiniMaxImageModel(id);
  return {
    minimax,
    dimensions: minimax
      ? id === "image-01-live" ? [] : IMAGE_DIMENSION_OPTIONS.filter((option) => !option.experimental || option.value === "2048x2048")
      : IMAGE_DIMENSION_OPTIONS,
    ratios: minimax
      ? IMAGE_RATIO_OPTIONS.filter((ratio) => ratio !== "9:21" && (id !== "image-01-live" || ratio !== "21:9"))
      : [...IMAGE_RATIO_OPTIONS],
  };
}

export function imageGenerationSize(model: string, size = "auto") {
  const capabilities = imageModelCapabilities(model);
  return capabilities.dimensions.some((option) => option.value === size) || capabilities.ratios.includes(size) ? size : "auto";
}

/** Keep displayed defaults and submitted parameters aligned after model changes. */
export function videoOutputOptions(model: string, mode: VideoGenerationMode, saved: {
  size?: string;
  videoAspectRatio?: string;
  videoResolution?: string;
  seconds?: number;
}) {
  const capabilities = videoModelCapabilities(model, mode);
  const hasControls = capabilities.native || capabilities.grok;
  const size = saved.size ?? saved.videoAspectRatio ?? "1280x720";
  const ratio = saved.videoAspectRatio ?? "16:9";
  const resolution = saved.videoResolution ?? "720p";
  const seconds = saved.seconds ?? 8;
  return {
    capabilities,
    hasControls,
    size: VIDEO_SIZE_OPTIONS.includes(size) ? size : "1280x720",
    aspectRatio: capabilities.native && (mode === "image" || mode === "first_last") ? "adaptive" : capabilities.ratios.includes(ratio) ? ratio : "16:9",
    resolution: capabilities.resolutions.includes(resolution) ? resolution : capabilities.resolutions[0],
    seconds: capabilities.durations.includes(seconds) ? seconds : capabilities.durations[0],
  };
}

// Defaults for CTMOAI relay models with no resolution suffix.
const ctmoaiSeedanceOptions: Record<string, { resolutions: string[]; minSeconds: number }> = {
  "doubao-seedance-2-0-260128": { resolutions: ["720p", "1080p"], minSeconds: 5 },
  "doubao-seedance-2-0-fast-260128": { resolutions: ["720p"], minSeconds: 5 },
  "doubao-seedance-2-0-mini-260615": { resolutions: ["720p"], minSeconds: 5 },
  "doubao-seedance-2-5-260628": { resolutions: ["720p", "1080p"], minSeconds: 5 },
  "seedance-2.0-933": { resolutions: ["auto"], minSeconds: 5 },
  "seedance-2.5-m": { resolutions: ["720p"], minSeconds: 4 },
  "seedance-2.5-n": { resolutions: ["720p"], minSeconds: 4 },
};

export function videoModelCapabilities(model: string, mode: VideoGenerationMode = "text") {
  const id = mediaModelBaseId(model);
  const xiaokId = xiaokModelBaseId(model);
  const xiaok = xiaokVideoOptions[xiaokId];
  const minimax = /^minimax-h3(?:-max)?$/.test(id);
  const magi = /(?:^|\/\s*)magi-2\.0(?:$|[-/_])/i.test(model.trim());
  const genericXiaok = xiaokId.startsWith("jimeng-sd-") && !xiaok;
  const seedance = /^seedance-2(?:\.0|\.5)?$/.test(id) || Boolean(xiaok) || magi || genericXiaok;
  const grok = id.startsWith("grok-imagine-video");
  const max = id.endsWith("-max");
  const version25 = id.endsWith("2.5");
  const grok15 = grok && id.includes("grok-imagine-video-1.5");
  const native = minimax || seedance;
  const modes: VideoGenerationMode[] = magi || genericXiaok ? ["text"] : native
    ? max ? ["text", "image", "first_last"] : ["text", "image", "first_last", "reference"]
    : grok15 ? ["image"] : grok ? ["text", "image", "reference", "video"] : ["text"];
  const fixedResolution = native ? model.trim().match(/[-_/](480p|720p|768p|1080p|1k|2k|4k)$/i)?.[1].toLowerCase() : undefined;
  const relay = ctmoaiSeedanceOptions[model.trim().replace(/^models\//i, "").toLowerCase()];
  const resolutions = fixedResolution ? [fixedResolution.endsWith("k") ? fixedResolution.toUpperCase() : fixedResolution] : magi || genericXiaok ? ["720p"] : relay ? relay.resolutions
    : xiaok ? xiaok.resolutions : minimax ? max ? ["480p", "768p"] : ["768p", "2K"]
    : seedance ? version25 ? ["480p", "720p", "1080p"] : ["480p", "720p", "1080p", "4K"]
    : grok15 ? ["480p", "720p", "1080p"] : ["480p", "720p"];
  const durations = magi || genericXiaok ? [5] : xiaok ? Array.from({ length: xiaok.maxSeconds - xiaok.minSeconds + 1 }, (_, index) => xiaok.minSeconds + index)
    : native ? [...(max || relay?.minSeconds === 5 ? [] : [4]), 5, 8, 10, 12, 15, ...(version25 ? [20, 30] : [])]
    : grok ? mode === "reference" ? [4, 8, 10] : [4, 8, 10, 12, 15] : [4, 8, 12];
  const ratios = magi || genericXiaok ? ["16:9"] : native ? ["21:9", "16:9", "4:3", "1:1", "3:4", "9:16"] : ["16:9", "9:16"];
  const referenceLimit = genericXiaok || magi || mode === "text" ? 0 : mode === "first_last" ? 2 : mode === "reference" ? xiaok?.images ?? (version25 ? 30 : native ? 9 : 7) : 1;
  // Match LevelUpAPI's per-kind and combined limits. Frame modes never take audio or video.
  const mixed = mode === "reference" && native && modes.includes("reference");
  const referenceVideoLimit = mixed ? xiaok?.videos ?? (version25 ? 10 : 3) : 0;
  const referenceAudioLimit = mixed ? xiaok?.audios ?? (version25 ? 10 : 3) : 0;
  const referenceTotalLimit = mixed && !xiaok && !version25 ? 12 : referenceLimit + referenceVideoLimit + referenceAudioLimit;
  const taskTypes: ("auto" | "reference" | "edit" | "extend")[] = xiaok?.editExtend && mode === "reference" ? ["auto", "reference", "edit", "extend"] : [];
  return { minimax, seedance, grok, grok15, native, xiaok: Boolean(xiaok) || genericXiaok, modes, resolutions, durations, ratios, referenceLimit, taskTypes,
    referenceVideoLimit, referenceAudioLimit, referenceTotalLimit,
    maxPromptCharacters: xiaok?.maxPromptCharacters ?? (magi || genericXiaok ? 32000 : 7000),
    audioRequiresImage: xiaok?.audioRequiresImage ?? false,
    audioRequiresImageVideo: xiaok?.audioRequiresImageVideo ?? false,
    supportsSmartDuration: xiaok?.smartDuration ?? false,
    smartDurationNeedsVideoRef: xiaok?.smartDurationNeedsVideoRef ?? false };
}
