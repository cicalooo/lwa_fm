-- Archives: "Extract here" and "Compress…".
--
-- Extracting looks into the archive first. When everything is in one folder
-- already, that folder lands here as it is; otherwise the items get a folder
-- named after the archive, so they never spill over the ones that are here.

local tools = require("lib.tools")

local M = { actions = {} }

--- What a program says went wrong: its first complaint, as the ones after it
--- tend to be about giving up. The second result is whether it was about the
--- password, which other programs would only ask for again.
---@param password string? The one that was tried.
local function reason(result, err, password)
  if not result then
    return err, false
  end
  -- Names of files are in stdout, and their question is no complaint.
  local said = result.stderr:lower():gsub("enter password[^:]*:", "")
  if
    said:find("passphrase", 1, true)
    or said:find("password", 1, true)
    or result.stdout:find("unable to get password", 1, true)
  then
    return password and "the password is wrong" or 'it has a password; use "Extract with password…"', true
  end
  return result.stderr:match("%S[^\r\n]*") or result.stdout:match("[^\r\n]*%S%s*$") or "the program failed", false
end

--- A path for `name` in `folder` that is free: "name.tar.gz", then
--- "name (2).tar.gz".
local function free_path(folder, name, ext)
  local path = dirfleet.path.join(folder, name .. ext)
  local number = 2
  while dirfleet.fs.exists(path) do
    path = dirfleet.path.join(folder, name .. " (" .. number .. ")" .. ext)
    number = number + 1
  end
  return path
end

--- Where an archive with these contents goes: the folder to extract into,
--- which exists afterwards, and what will be new.
---@param entries string[]
---@return { folder: string, new: string }?, string? error
local function place_for(item, stem, entries)
  local here = dirfleet.path.parent(item.path)
  local root = tools.single_root(entries)
  if root then
    local new = dirfleet.path.join(here, root)
    if not dirfleet.fs.exists(new) then
      return { folder = here, new = new }
    end
  end
  local folder = free_path(here, stem, "")
  local made, err = dirfleet.fs.mkdir(folder)
  if not made then
    return nil, err
  end
  return { folder = folder, new = folder }
end

--- Whether there is any data in `path`, a file or a folder.
local function holds_data(path, depth)
  depth = depth or 0
  -- A link that leads around in circles.
  if depth > 32 then
    return true
  end
  local stat = dirfleet.fs.stat(path)
  if not stat or not stat.is_dir then
    return stat ~= nil and stat.size > 0
  end
  for _, entry in ipairs(dirfleet.fs.read_dir(path) or {}) do
    if holds_data(entry.path, depth + 1) then
      return true
    end
  end
  return false
end

--- What to say when no program could extract it all. What did come out may be
--- all that is left of a damaged archive, so only empty files are cleared up,
--- as an archive with a password leaves them.
local function failed(place, err)
  if not place or not dirfleet.fs.exists(place.new) then
    return { error = err }
  end
  if not holds_data(place.new) then
    dirfleet.ops.trash({ place.new })
    return { error = err }
  end
  return { error = err .. " (what could be extracted is in " .. dirfleet.path.name(place.new) .. ")" }
end

--- What programs that ask for the password read.
local function answer(password)
  return password and password .. "\n"
end

---@param ctx Context
---@param item Target
---@param password string?
local function extract(ctx, item, password)
  local names = {}
  for _, target in ipairs(ctx.targets) do
    names[#names + 1] = target.name
  end
  if tools.later_part(item.name, names) then
    return
  end
  local stem = tools.stem(item.name)
  if not stem then
    return { error = "this is a single compressed file, not an archive" }
  end
  local readers = tools.readers(item.ext, password)
  if #readers == 0 then
    return { error = "no program that extracts it is installed; try 7-Zip" .. (password and "" or " or bsdtar") }
  end
  dirfleet.job.progress(0, item.name)
  -- Chosen once, so that a program picks up where another one gave up.
  local place, err
  for _, tool in ipairs(readers) do
    -- As they come, since only so much of the output is kept.
    local lines = {}
    local result, run_err = dirfleet.process.run({
      cmd = tool.cmd,
      args = tool.list(item.path, password),
      stdin = answer(password),
      on_line = function(line)
        lines[#lines + 1] = line
      end,
    })
    if result and result.ok and not place then
      place, run_err = place_for(item, stem, tool.entries(lines))
      if not place then
        return { error = run_err }
      end
    end
    if result and result.ok then
      result, run_err = dirfleet.process.run({
        cmd = tool.cmd,
        args = tool.extract(item.path, place.folder, password),
        stdin = answer(password),
        percent = tool.percent,
      })
      dirfleet.app.refresh()
      if result and result.ok then
        if #ctx.targets == 1 then
          dirfleet.app.select(place.new)
        end
        return
      end
    end
    if dirfleet.job.cancelled() then
      return failed(place, "cancelled")
    end
    local why, locked = reason(result, run_err, password)
    if locked then
      return failed(place, why)
    end
    -- The first program's complaint: it is the one that knows most formats.
    err = err or why
  end
  return failed(place, err)
end

M.actions.extract = {
  run_item = function(ctx, item)
    return extract(ctx, item)
  end,
}

M.actions.extract_locked = {
  run_item = function(ctx, item, values)
    return extract(ctx, item, values.password)
  end,
}

--- The folder all items are in, or nil for search results from several.
---@param targets Target[]
local function common_folder(targets)
  local folder = dirfleet.path.parent(targets[1].path)
  for _, target in ipairs(targets) do
    if dirfleet.path.parent(target.path) ~= folder then
      return nil
    end
  end
  return folder
end

M.actions.pack = {
  ---@param ctx Context
  ---@return Form
  form = function(ctx)
    local single = #ctx.targets == 1
    local folder = common_folder(ctx.targets)
    if not folder then
      return {
        title = "Compress " .. #ctx.targets .. " items",
        blocked = true,
        fields = { { type = "info", text = "The items are in different folders. Compress one folder at a time." } },
      }
    end
    local formats = {}
    for _, format in ipairs(tools.formats) do
      formats[#formats + 1] = { format.value, format.label }
    end
    local name = single and (ctx.targets[1].is_dir and ctx.targets[1].name or ctx.targets[1].stem)
      or dirfleet.path.name(folder)
    return {
      title = single and ("Compress " .. ctx.targets[1].name) or ("Compress " .. #ctx.targets .. " items"),
      submit = "Compress",
      fields = {
        { id = "name", type = "text", label = "Name", default = name, required = true },
        { id = "format", type = "choice", label = "Format", options = formats, default = "zip" },
        {
          id = "level",
          type = "choice",
          label = "Compression",
          options = { { "fast", "Fast" }, { "normal", "Normal" }, { "best", "Smallest" } },
          default = "normal",
        },
        {
          id = "password",
          type = "text",
          label = "Password",
          placeholder = "None",
          help = "Needs 7-Zip. ZIP files with one open in 7-Zip and the like, not in Windows Explorer.",
          visible_if = { field = "format", ["in"] = { "zip", "7z" } },
        },
      },
    }
  end,

  validate = function(_, values)
    if values.name:find("[/\\]") then
      return { name = "The name can't contain / or \\" }
    end
  end,

  ---@param ctx Context
  run = function(ctx, values)
    local folder = common_folder(ctx.targets)
    local format
    for _, each in ipairs(tools.formats) do
      if each.value == values.format then
        format = each
      end
    end
    if not folder or not format then
      return { error = "nothing to compress" }
    end
    local names = {}
    for _, target in ipairs(ctx.targets) do
      names[#names + 1] = target.name
    end
    local archive = free_path(folder, values.name, "." .. format.ext)
    local locks = format.value == "zip" or format.value == "7z"
    local password = locks and values.password ~= "" and values.password or nil
    local writers = tools.writers(archive, names, format.value, values.level, password)
    if #writers == 0 and password then
      return { error = "only 7-Zip can set a password, and it is not installed" }
    end
    if #writers == 0 then
      return { error = "no program that makes " .. format.label .. " files is installed" }
    end
    dirfleet.job.progress(0, dirfleet.path.name(archive))
    local err
    for _, writer in ipairs(writers) do
      local result, run_err = dirfleet.process.run({
        cmd = writer.cmd,
        args = writer.args,
        cwd = folder,
        output = archive,
        stdin = answer(password),
        percent = writer.percent,
      })
      if result and result.ok then
        dirfleet.app.refresh()
        dirfleet.app.select(archive)
        return
      end
      err = reason(result, run_err)
      if dirfleet.job.cancelled() then
        return { error = "cancelled" }
      end
    end
    return { error = err }
  end,
}

return M
