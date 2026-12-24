-- FFmpeg arguments for a conversion. Pure: no dirfleet calls, so it is
-- easy to test.

local A = {}

---@class ConvertOptions
---@field format "mp4"|"mkv"|"webm"|"av1"|"gif"|"mp3"
---@field quality? "fast"|"balanced"|"high"|"size"
---@field size? number With quality "size": the most megabytes the result may take.
---@field nvenc? boolean Encode H.264 on an NVIDIA GPU.
---@field video_rate? integer Bits per second, in place of a quality.
---@field audio_rate? integer Bits per second.
---@field scale? "src"|"1080"|"720"|"480"
---@field audio? boolean Keep the audio track (default true).
---@field start? number Start of the fragment, in seconds.
---@field finish? number End of the fragment, in seconds.

A.formats = {
  { value = "mp4", label = "MP4 (H.264 + AAC)", ext = "mp4", encoder = "libx264" },
  { value = "mkv", label = "MKV (H.264 + AAC)", ext = "mkv", encoder = "libx264" },
  { value = "webm", label = "WebM (VP9 + Opus)", ext = "webm", encoder = "libvpx-vp9" },
  { value = "av1", label = "WebM (AV1 + Opus)", ext = "webm", encoder = "libsvtav1" },
  { value = "gif", label = "Animated GIF", ext = "gif", encoder = "gif" },
  { value = "mp3", label = "Audio only (MP3)", ext = "mp3", encoder = "libmp3lame" },
}

---@return table?
function A.format(value)
  for _, format in ipairs(A.formats) do
    if format.value == value then
      return format
    end
  end
end

local QUALITY = {
  fast = { crf = 28, preset = "veryfast", cq = 28, nvenc = "p4", vp9 = 38, vp9_speed = 4, av1 = 40, av1_preset = 10 },
  balanced = { crf = 23, preset = "medium", cq = 21, nvenc = "p5", vp9 = 32, vp9_speed = 4, av1 = 32, av1_preset = 8 },
  high = { crf = 18, preset = "slow", cq = 17, nvenc = "p7", vp9 = 24, vp9_speed = 2, av1 = 24, av1_preset = 6 },
}

-- Bits per second. Without a limit of its own NVENC stops at about 12 Mb/s,
-- whatever quality is asked for.
local MAX_RATE = 200000000
local MIN_VIDEO, MIN_AUDIO, MAX_AUDIO = 50000, 48000, 192000
-- What the container leaves for the video and audio.
local PAYLOAD = 0.97

--- The fewest bytes `duration` seconds can sensibly fit in.
---@return number
function A.least_bytes(duration, audio)
  return (MIN_VIDEO + (audio and MIN_AUDIO or 0)) * duration / 8 / PAYLOAD
end

--- The video and audio bit rates that fill `bytes` in `duration` seconds.
---@return integer, integer
function A.rates(bytes, duration, audio)
  local total = bytes * 8 * PAYLOAD / duration
  local sound = audio and math.max(MIN_AUDIO, math.min(MAX_AUDIO, total * 0.1)) or 0
  return math.floor(math.min(total - sound, MAX_RATE / 2)), math.floor(sound)
end

local function seconds(value)
  return string.format("%.3f", value)
end

--- The FFmpeg arguments converting `input` to `output`.
---@param input string
---@param output string
---@param o ConvertOptions
---@return string[]
function A.build(input, output, o)
  local args = {}
  local function add(...)
    for _, value in ipairs({ ... }) do
      args[#args + 1] = tostring(value)
    end
  end
  -- Before -i, -ss seeks quickly and -to is a time in the input.
  if o.start and o.start > 0 then
    add("-ss", seconds(o.start))
  end
  if o.finish then
    add("-to", seconds(o.finish))
  end
  add("-i", input)
  local quality = QUALITY[o.quality or "balanced"] or QUALITY.balanced
  local height = o.scale and o.scale ~= "src" and tonumber(o.scale) or nil
  local audio = o.audio ~= false
  if o.format == "mp3" then
    add("-vn", "-c:a", "libmp3lame", "-q:a", "2")
  elseif o.format == "gif" then
    local scale = height and ("scale=-2:" .. height) or "scale='min(480,iw)':-2"
    add("-vf", "fps=12," .. scale .. ":flags=lanczos,split[a][b];[a]palettegen[p];[b][p]paletteuse", "-an")
  else
    local rate = o.video_rate
    local webm = o.format == "webm" or o.format == "av1"
    local filter = height and ("scale=-2:" .. height)
    if o.format == "webm" then
      add("-c:v", "libvpx-vp9", "-b:v", rate or 0)
      if not rate then
        add("-crf", quality.vp9)
      end
      add("-row-mt", "1", "-tile-columns", "2", "-cpu-used", quality.vp9_speed)
    elseif o.format == "av1" then
      add("-c:v", "libsvtav1", rate and "-b:v" or "-crf", rate or quality.av1)
      add("-preset", quality.av1_preset)
    else
      add("-c:v", o.nvenc and "h264_nvenc" or "libx264")
      if rate then
        add("-b:v", rate, "-maxrate", rate * 2, "-bufsize", rate * 2)
      elseif o.nvenc then
        add("-rc", "vbr", "-cq", quality.cq, "-b:v", 0, "-maxrate", MAX_RATE, "-bufsize", MAX_RATE * 2)
      else
        add("-crf", quality.crf)
      end
      add("-preset", o.nvenc and quality.nvenc or quality.preset, "-pix_fmt", "yuv420p")
      if not o.nvenc then
        -- x264 refuses odd sizes, which screen recordings often have.
        filter = filter or "crop=trunc(iw/2)*2:trunc(ih/2)*2"
      end
    end
    if webm then
      -- What players support, keeping the 10 bits of HDR.
      filter = (filter and filter .. "," or "") .. "format=yuv420p|yuv420p10le"
    end
    if filter then
      add("-vf", filter)
    end
    if not audio then
      add("-an")
    elseif webm then
      -- Opus doesn't know the 5.1 layout that DVDs and TV use.
      add("-af", "aformat=channel_layouts=7.1|5.1|stereo|mono")
      add("-c:a", "libopus", "-b:a", o.audio_rate or "128k")
    else
      add("-c:a", "aac", "-b:a", o.audio_rate or "192k")
    end
    if o.format == "mp4" then
      add("-movflags", "+faststart")
    end
  end
  add(output)
  return args
end

return A
