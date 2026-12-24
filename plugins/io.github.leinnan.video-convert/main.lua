-- Video Converter: "Convert to MP4" turns clip.mov into clip.mp4 next to
-- it; "Convert video…" asks for the format, quality or file size, height and
-- fragment. H.264 is encoded on an NVIDIA GPU where there is one.

local args = require("lib.args")

local M = { actions = {} }

-- As the app shows sizes.
local MB = 1024 * 1024

--- Where the output goes, or nil to skip. Never the input itself.
---@return string?, boolean
local function output_for(input, ext, exists)
  local output = dirfleet.path.with_ext(input, ext)
  local same = output:lower() == input:lower()
  if same or dirfleet.fs.exists(output) then
    if not same and exists == "skip" then
      return nil, false
    end
    if not same and exists == "overwrite" then
      return output, true
    end
    output = dirfleet.path.unique(output)
  end
  return output, false
end

--- The last line of FFmpeg's error output.
local function last_line(text)
  local line
  for each in (text or ""):gmatch("[^\r\n]+") do
    line = each
  end
  return line or "FFmpeg failed"
end

--- Seconds of video to convert, when known.
---@param o ConvertOptions
---@param info MediaInfo?
---@return number?
local function length(o, info)
  local duration = info and info.duration
  if o.finish then
    return o.finish - (o.start or 0)
  end
  return duration and duration - (o.start or 0)
end

--- Sets the bit rates that fill the target size. Returns its bytes, nil when
--- there is no target, or nil and why it can't be met.
---@param o ConvertOptions
---@param info MediaInfo?
---@return number?, string?
local function fit(o, info)
  if o.quality ~= "size" or o.format == "gif" or o.format == "mp3" then
    return nil
  end
  local duration = length(o, info)
  if not duration or duration <= 0 then
    return nil, "A target size needs a video with a known length"
  end
  local audio = o.audio and (not info or info.has_audio)
  local bytes, least = o.size * MB, args.least_bytes(duration, audio)
  if bytes < least then
    return nil, string.format("Too small for this length: use at least %.1f MB", math.ceil(least / MB * 10) / 10)
  end
  o.video_rate, o.audio_rate = args.rates(bytes, duration, audio)
  return bytes
end

---@param ctx Context
---@param item Target
---@param o ConvertOptions
---@param select boolean
local function convert(ctx, item, o, exists, select)
  local format = args.format(o.format)
  if not format then
    return { error = "unknown format " .. tostring(o.format) }
  end
  local output, overwrite = output_for(item.path, format.ext, exists)
  if not output then
    return { skipped = true }
  end
  local info = dirfleet.media.probe(item.path)
  local limit, problem = fit(o, info)
  if problem then
    return { error = problem }
  end
  o.nvenc = o.nvenc and format.encoder == "libx264" and dirfleet.ffmpeg.encoders()["h264_nvenc"]
  local first_rate, tries = o.video_rate, 0
  while true do
    local result, err = dirfleet.ffmpeg.run({
      args = args.build(item.path, output, o),
      output = output,
      overwrite = overwrite,
      duration = length(o, info),
    })
    if not result then
      return { error = err }
    end
    if result.ok then
      local made = limit and dirfleet.fs.stat(output)
      if not made or made.size <= limit then
        break
      end
      -- Encoders only aim for a bit rate, and miss it most on short videos.
      tries = tries + 1
      if tries > 3 then
        return { error = "Still " .. dirfleet.fmt.size(made.size) .. ": choose a lower height or a larger size" }
      end
      dirfleet.job.progress(0, "Too big, converting again…")
      overwrite = true
      if o.nvenc and tries == 2 then
        -- x264 gets lower than NVENC can.
        o.nvenc, o.video_rate = false, first_rate
      else
        o.video_rate = math.floor(o.video_rate * limit / made.size * 0.97)
      end
    elseif o.nvenc then
      -- FFmpeg lists NVENC without an NVIDIA GPU too, and it doesn't take
      -- very small or very large videos.
      dirfleet.log.warn("NVENC failed, using the CPU: " .. last_line(result.stderr))
      o.nvenc = false
    else
      return { error = last_line(result.stderr) }
    end
  end
  if select and #ctx.targets == 1 then
    dirfleet.app.select(output)
  end
end

M.actions.to_mp4 = {
  run_item = function(ctx, item)
    local o = { format = "mp4", quality = "balanced", scale = "src", audio = true, nvenc = true }
    return convert(ctx, item, o, "rename", true)
  end,
}

--- The submitted form as options.
---@return ConvertOptions
local function options(ctx, v)
  local o = {
    format = v.format,
    quality = v.quality,
    size = v.size,
    scale = v.scale,
    audio = v.audio,
    nvenc = v.encoder ~= "cpu",
  }
  if v.range == "part" and #ctx.targets == 1 then
    o.start, o.finish = v.start, v.finish
  end
  return o
end

M.actions.convert = {
  ---@param ctx Context
  ---@return Form
  form = function(ctx)
    local single = #ctx.targets == 1
    local first = ctx.targets[1]
    local info = dirfleet.media.probe(first.path)
    local summary
    if single and info then
      local parts = {}
      if info.width then
        parts[#parts + 1] = info.width .. "×" .. info.height
      end
      if info.video_codec then
        parts[#parts + 1] = info.video_codec .. (info.audio_codec and (" + " .. info.audio_codec) or "")
      end
      if info.fps then
        parts[#parts + 1] = string.format("%.3g fps", info.fps)
      end
      if info.duration then
        parts[#parts + 1] = dirfleet.fmt.duration(info.duration)
      end
      summary = table.concat(parts, " · ")
    elseif single and not dirfleet.ffmpeg.available() then
      summary = "FFmpeg will be downloaded the first time it's needed."
    elseif single then
      summary = "Couldn't read this video's details."
    else
      summary = #ctx.targets .. " videos, each converted next to the original."
    end

    -- Offer only what this FFmpeg can encode (all, when it isn't known yet).
    local encoders = dirfleet.ffmpeg.encoders()
    local known = next(encoders) ~= nil
    local formats = {}
    for _, format in ipairs(args.formats) do
      if not known or encoders[format.encoder] then
        formats[#formats + 1] = { format.value, format.label }
      end
    end

    local duration = info and info.duration
    local can_cut = single and duration ~= nil
    local form = {
      title = single and ("Convert " .. first.name) or ("Convert " .. #ctx.targets .. " videos"),
      submit = "Convert",
      remember = true,
      fields = {
        { type = "info", text = summary },
        { id = "format", type = "choice", label = "Format", options = formats, default = "mp4" },
        {
          id = "quality",
          type = "choice",
          label = "Quality",
          options = {
            { "fast", "Smaller, faster" },
            { "balanced", "Balanced" },
            { "high", "Higher quality" },
            { "size", "Target size" },
          },
          default = "balanced",
          visible_if = { field = "format", not_in = { "mp3", "gif" } },
        },
        {
          id = "size",
          type = "float",
          label = "Target size (MB)",
          default = 10,
          min = 0.1,
          step = 0.5,
          help = "Each converted video takes at most this much",
          visible_if = { field = "quality", equals = "size" },
          enabled_if = { field = "format", not_in = { "mp3", "gif" } },
        },
        {
          id = "scale",
          type = "choice",
          label = "Height",
          options = { { "src", "Same as the source" }, { "1080", "1080p" }, { "720", "720p" }, { "480", "480p" } },
          default = "src",
          visible_if = { field = "format", not_equals = "mp3" },
        },
        {
          id = "range",
          type = "radio",
          label = "Convert",
          options = { { "all", "Whole video" }, { "part", "A fragment" } },
          default = "all",
          enabled = can_cut,
          help = not can_cut and "Fragments need a single video with a known length" or nil,
        },
        {
          id = "start",
          type = "time",
          label = "From",
          default = 0,
          min = 0,
          max = duration,
          visible_if = { field = "range", equals = "part" },
        },
        {
          id = "finish",
          type = "time",
          label = "To",
          default = duration or 0,
          min = 0,
          max = duration,
          visible_if = { field = "range", equals = "part" },
        },
        {
          id = "audio",
          type = "bool",
          label = "Keep audio",
          default = true,
          visible_if = { field = "format", not_in = { "mp3", "gif" } },
        },
        {
          id = "exists",
          type = "choice",
          label = "If the file exists",
          options = { { "rename", "Keep both" }, { "skip", "Skip" }, { "overwrite", "Replace it" } },
          default = "rename",
        },
        { id = "select", type = "bool", label = "Select the result", default = true },
      },
    }
    if not known or encoders["h264_nvenc"] then
      table.insert(form.fields, 3, {
        id = "encoder",
        type = "choice",
        label = "Encoder",
        options = { { "nvenc", "NVIDIA GPU (NVENC)" }, { "cpu", "CPU (x264)" } },
        default = "nvenc",
        help = "NVENC is much faster. Without an NVIDIA GPU the CPU is used.",
        visible_if = { field = "format", ["in"] = { "mp4", "mkv" } },
      })
    end
    return form
  end,

  validate = function(ctx, v)
    if #ctx.targets == 1 and v.range == "part" and v.finish <= v.start then
      return { finish = "Must be after the start" }
    end
    if #ctx.targets == 1 and v.quality == "size" then
      local _, problem = fit(options(ctx, v), dirfleet.media.probe(ctx.targets[1].path))
      return problem and { size = problem }
    end
  end,

  run_item = function(ctx, item, v)
    return convert(ctx, item, options(ctx, v), v.exists, v.select)
  end,
}

---@param ctx Context
---@return InspectorRow[]?
function M.inspector(ctx)
  local info = dirfleet.media.probe(ctx.targets[1].path)
  if not info then
    return nil
  end
  local rows = {}
  local function add(label, value)
    if value then
      rows[#rows + 1] = { label, value }
    end
  end
  add("Duration", info.duration and dirfleet.fmt.duration(info.duration))
  add("Resolution", info.width and (info.width .. " × " .. info.height))
  add("Frame rate", info.fps and string.format("%.3g fps", info.fps))
  add("Video", info.video_codec)
  add("Audio", info.audio_codec or (info.has_video and "None") or nil)
  add("Bit rate", info.bit_rate and string.format("%d kb/s", info.bit_rate // 1000))
  return rows
end

return M
