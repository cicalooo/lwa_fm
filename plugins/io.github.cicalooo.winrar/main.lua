-- WinRAR's command line program as actions. The usual switches have fields,
-- and "More switches" and "Another command" take all the others.

local rar = require("lib.args")

local M = { actions = {} }

local function installed()
  local result = dirfleet.process.run({ cmd = "rar", args = { "-inul" }, timeout = 10 })
  return result ~= nil
end

--- The form that says why there is nothing to fill in.
local function blocked(title, text)
  return { title = title, blocked = true, fields = { { type = "info", text = text } } }
end

--- Runs rar, answering its questions from `stdin`.
local function run(args, options)
  options = options or {}
  options.cmd = "rar"
  options.args = args
  options.percent = true
  return dirfleet.process.run(options)
end

local function answer(password)
  return password and password ~= "" and password .. "\n" or nil
end

--- A path for `name` in `folder` that is free: "name.rar", "name (2).rar".
local function free_path(folder, name, ext)
  local path = dirfleet.path.join(folder, name .. ext)
  local number = 2
  while dirfleet.fs.exists(path) do
    path = dirfleet.path.join(folder, name .. " (" .. number .. ")" .. ext)
    number = number + 1
  end
  return path
end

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

local password = { id = "password", type = "text", label = "Password", placeholder = "None" }
local extra = {
  id = "extra",
  type = "text",
  label = "More switches",
  placeholder = "None",
  help = "Any other switches of rar, such as -tl or -ta20260101. Run rar -? in a terminal for the list.",
}

local function check_extra(errors, values)
  local _, err = rar.split(values.extra)
  errors.extra = err
  return errors
end

M.actions.create = {
  ---@param ctx Context
  ---@return Form
  form = function(ctx)
    local single = #ctx.targets == 1
    local title = "Add " .. (single and ctx.targets[1].name or #ctx.targets .. " items") .. " to a RAR archive"
    local folder = common_folder(ctx.targets)
    if not installed() then
      return blocked(title, rar.missing)
    elseif not folder then
      return blocked(title, "The items are in different folders. Add one folder at a time.")
    end
    for _, target in ipairs(ctx.targets) do
      if target.name:find("[*?]") then
        return blocked(title, "rar takes * and ? in “" .. target.name .. "” for other files too. Rename it first.")
      end
    end
    local name = single and (ctx.targets[1].is_dir and ctx.targets[1].name or ctx.targets[1].stem)
      or dirfleet.path.name(folder)
    return {
      title = title,
      submit = "Add",
      fields = {
        { id = "name", type = "text", label = "Name", default = name, required = true },
        {
          id = "exists",
          type = "choice",
          label = "If it exists",
          options = {
            { "new", "Make another one" },
            { "add", "Add and replace files" },
            { "update", "Add files, replace older ones" },
            { "fresh", "Only update files in it" },
            { "sync", "Make it match, removing others" },
          },
          default = "new",
        },
        {
          id = "level",
          type = "choice",
          label = "Compression",
          options = {
            { "0", "Store only" },
            { "1", "Fastest" },
            { "2", "Fast" },
            { "3", "Normal" },
            { "4", "Good" },
            { "5", "Best" },
          },
          default = "3",
        },
        password,
        {
          id = "hide_names",
          type = "bool",
          label = "Hide the file names too",
          visible_if = { field = "password", not_equals = "" },
        },
        {
          id = "trash",
          type = "bool",
          label = "Move the originals to the trash",
          help = "Once the archive is made and tested.",
          -- That one leaves new files out.
          visible_if = { field = "exists", not_equals = "fresh" },
        },
        {
          type = "group",
          label = "Parts and repair",
          fields = {
            {
              id = "volume",
              type = "text",
              label = "Split into parts of",
              placeholder = "One file",
              help = "Such as 700m or 4g. The parts get a folder of their own.",
              enabled_if = { field = "exists", equals = "new" },
            },
            {
              id = "recovery_volumes",
              type = "int",
              label = "Recovery parts",
              help = "Each can stand in for any part that is missing.",
              default = 0,
              min = 0,
              max = 99,
              visible_if = { field = "volume", not_equals = "" },
            },
            {
              id = "recovery",
              type = "int",
              label = "Recovery record, %",
              help = "Lets rar repair damage up to about this much of the archive.",
              default = 0,
              min = 0,
              max = 100,
            },
          },
        },
        {
          type = "group",
          label = "Advanced",
          fields = {
            {
              id = "dictionary",
              type = "choice",
              label = "Dictionary",
              options = {
                { "", "Default" },
                { "4m", "4 MB" },
                { "32m", "32 MB" },
                { "128m", "128 MB" },
                { "512m", "512 MB" },
                { "1g", "1 GB" },
                { "4g", "4 GB" },
              },
              default = "",
              help = "Larger ones pack better, and take that much memory to extract.",
            },
            { id = "solid", type = "bool", label = "Solid", help = "Smaller with many similar files." },
            {
              id = "sfx",
              type = "bool",
              label = "Extracts itself",
              help = "Makes a program instead of a .rar file.",
              enabled_if = { field = "exists", equals = "new" },
            },
            { id = "test", type = "bool", label = "Test it afterwards" },
            { id = "lock", type = "bool", label = "Lock against changes" },
            { id = "exclude", type = "text", label = "Leave out", placeholder = "*.tmp; *.bak" },
            extra,
          },
        },
      },
    }
  end,

  validate = function(_, values)
    local errors = {}
    if values.name:find("[/\\*?]") then
      errors.name = "The name can't contain / \\ * or ?"
    end
    if values.exists == "new" and values.volume ~= "" and not values.volume:match("^%d+[kKmMgGtT]$") then
      errors.volume = "A number and k, m, g or t, such as 700m"
    end
    local left_out = #rar.masks(values.exclude) + #(rar.split(values.extra) or {}) > 0
    if values.trash and values.exists ~= "fresh" and left_out then
      errors.trash = "Not with files left out or more switches: what isn't in the archive would go too"
    end
    return check_extra(errors, values)
  end,

  ---@param ctx Context
  run = function(ctx, values)
    local folder = common_folder(ctx.targets)
    if not folder then
      return { error = "the items are in different folders" }
    end
    local names, paths = {}, {}
    for _, target in ipairs(ctx.targets) do
      names[#names + 1] = target.name
      paths[#paths + 1] = target.path
    end
    local options = { cwd = folder, stdin = answer(values.password) }
    local archive, shown
    local verb = "a"
    if values.exists == "new" then
      local split = values.volume and values.volume ~= ""
      local ext = values.sfx and (dirfleet.os == "windows" and ".exe" or ".sfx") or ".rar"
      if split then
        shown = free_path(folder, values.name, "")
        local made, err = dirfleet.fs.mkdir(shown)
        if not made then
          return { error = err }
        end
        archive = dirfleet.path.join(shown, values.name .. ext)
      else
        archive = free_path(folder, values.name, ext)
        options.output = archive
      end
    else
      values.volume, values.sfx = nil, nil
      archive = dirfleet.path.join(folder, values.name .. ".rar")
      verb = ({ update = "u", fresh = "f" })[values.exists] or "a"
    end
    dirfleet.job.progress(0, dirfleet.path.name(archive))
    local result, err = run(rar.create(values, archive, names, verb), options)
    dirfleet.app.refresh()
    if not result or not result.ok then
      if shown and #(dirfleet.fs.read_dir(shown) or {}) == 0 then
        dirfleet.ops.trash(shown)
      end
      return { error = rar.reason(result, err, values.password) }
    end
    if values.trash and values.exists ~= "fresh" then
      dirfleet.ops.trash(paths)
    end
    dirfleet.app.select(shown or archive)
  end,
}

M.actions.extract = {
  ---@param ctx Context
  ---@return Form
  form = function(ctx)
    local title = "Extract " .. (#ctx.targets == 1 and ctx.targets[1].name or #ctx.targets .. " archives")
    if not installed() then
      return blocked(title, rar.missing)
    end
    return {
      title = title,
      submit = "Extract",
      fields = {
        {
          id = "folder",
          type = "path",
          mode = "folder",
          label = "Into",
          default = dirfleet.path.parent(ctx.targets[1].path),
          required = true,
        },
        { id = "own", type = "bool", label = "In a folder named after the archive", default = true },
        {
          id = "exists",
          type = "choice",
          label = "Files that exist",
          options = {
            { "skip", "Keep" },
            { "newer", "Replace older ones" },
            { "replace", "Replace" },
            { "rename", "Keep both" },
          },
          default = "skip",
        },
        password,
        { id = "only", type = "text", label = "Only these", placeholder = "*.jpg; docs/*" },
        { id = "flat", type = "bool", label = "Leave out the folders inside" },
        { id = "keep_broken", type = "bool", label = "Keep damaged files" },
        extra,
      },
    }
  end,

  validate = function(_, values)
    local errors = {}
    if not dirfleet.path.is_absolute(values.folder) then
      errors.folder = "Choose a folder"
    end
    return check_extra(errors, values)
  end,

  ---@param ctx Context
  ---@param item Target
  run_item = function(ctx, item, values)
    local names = {}
    for _, target in ipairs(ctx.targets) do
      names[#names + 1] = target.name
    end
    if rar.later_part(item.name, names) then
      return
    end
    local folder = values.folder
    if values.own then
      folder = dirfleet.path.join(folder, rar.stem(item.name))
    end
    dirfleet.job.progress(0, item.name)
    local result, err = run(rar.extract(values, item.path, folder), { stdin = answer(values.password) })
    dirfleet.app.refresh()
    if not result or not result.ok then
      return { error = rar.reason(result, err, values.password) }
    end
    if #ctx.targets == 1 and values.own then
      dirfleet.app.select(folder)
    end
  end,
}

M.actions.contents = {
  ---@param ctx Context
  run = function(ctx)
    local item = ctx.targets[1]
    -- As they come, since only so much of the output is kept.
    local lines = {}
    local result, err = run({ "lt", "-idc", "-p-", "--", item.path }, {
      on_line = function(line)
        lines[#lines + 1] = line
      end,
    })
    if not result or not result.ok then
      return { error = rar.reason(result, err) }
    end
    local rows = {}
    for _, file in ipairs(rar.contents(lines)) do
      rows[#rows + 1] = {
        cells = {
          name = file.name .. (file.folder and "/" or ""),
          size = not file.folder and file.size or nil,
          packed = not file.folder and file.packed or nil,
          ratio = file.ratio,
          modified = file.modified,
        },
      }
    end
    dirfleet.app.show_table({
      title = item.name,
      subtitle = "{count} items",
      columns = {
        { id = "name", label = "Name" },
        { id = "size", label = "Size", kind = "size" },
        { id = "packed", label = "Packed", kind = "size" },
        { id = "ratio", label = "Ratio" },
        { id = "modified", label = "Modified" },
      },
      rows = rows,
      sort = { column = "name" },
    })
  end,
}

local function for_tool(...)
  return { field = "tool", ["in"] = { ... } }
end

M.actions.tools = {
  ---@param ctx Context
  ---@return Form
  form = function(ctx)
    local title = "RAR tools: " .. ctx.targets[1].name
    if not installed() then
      return blocked(title, rar.missing)
    end
    return {
      title = title,
      submit = "Run",
      fields = {
        {
          id = "tool",
          type = "choice",
          label = "Do",
          options = {
            { "test", "Test the archive" },
            { "repair", "Repair it" },
            { "rebuild", "Rebuild missing parts" },
            { "recovery", "Add a recovery record" },
            { "volumes", "Make recovery parts" },
            { "comment", "Set the comment" },
            { "rename", "Rename a file in it" },
            { "delete", "Delete files in it" },
            { "find", "Find text in its files" },
            { "lock", "Lock it against changes" },
            { "sfx", "Make it extract itself" },
            { "unsfx", "Make it a plain archive again" },
            { "custom", "Another command" },
          },
          default = "test",
        },
        {
          id = "recovery",
          type = "int",
          label = "Size, %",
          default = 5,
          min = 1,
          max = 100,
          visible_if = for_tool("recovery"),
        },
        { id = "volumes", type = "int", label = "Parts", default = 1, min = 1, max = 99, visible_if = for_tool("volumes") },
        { id = "comment", type = "multiline", label = "Comment", visible_if = for_tool("comment") },
        { id = "from", type = "text", label = "Name in it", required = true, visible_if = for_tool("rename") },
        { id = "to", type = "text", label = "New name", required = true, visible_if = for_tool("rename") },
        {
          id = "masks",
          type = "text",
          label = "Files",
          placeholder = "*.tmp; docs/old.txt",
          required = true,
          visible_if = for_tool("delete"),
        },
        { id = "text", type = "text", label = "Text", required = true, visible_if = for_tool("find") },
        {
          id = "command",
          type = "text",
          label = "Command",
          placeholder = "ch -tl",
          help = "A command of rar with its switches, and then the files in the archive it is for.",
          required = true,
          visible_if = for_tool("custom"),
        },
        {
          id = "password",
          type = "text",
          label = "Password",
          placeholder = "None",
          -- Setting a comment reads that from stdin instead.
          visible_if = { field = "tool", not_in = { "comment", "lock", "repair", "rebuild", "volumes" } },
        },
      },
    }
  end,

  validate = function(_, values)
    local errors = {}
    if values.tool == "custom" then
      local args, err = rar.split(values.command)
      if not args then
        errors.command = err
      elseif not args[1] or args[1]:sub(1, 1) == "-" then
        errors.command = "Start with the command, such as ch or t"
      end
    end
    return errors
  end,

  ---@param ctx Context
  run = function(ctx, values)
    local item = ctx.targets[1]
    local folder = dirfleet.path.parent(item.path)
    dirfleet.job.progress(0, item.name)
    local comment = values.tool == "comment"
    local args = rar.tool(values, item.path)
    local options = { cwd = folder, stdin = comment and (values.comment or "") or answer(values.password) }
    local made = ({ sfx = dirfleet.os == "windows" and ".exe" or ".sfx", unsfx = ".rar" })[values.tool]
    if made and dirfleet.fs.exists(dirfleet.path.join(folder, dirfleet.path.stem(item.path) .. made)) then
      -- rar would replace it without asking.
      return { error = dirfleet.path.stem(item.path) .. made .. " exists already" }
    end
    local fixed
    if values.tool == "repair" then
      -- It leaves "fixed.name.rar" or "rebuilt.name.rar", which replace older ones.
      fixed = free_path(folder, rar.stem(item.name) .. " repaired", "")
      local ready, err = dirfleet.fs.mkdir(fixed)
      if not ready then
        return { error = err }
      end
      args = { "r", "-y", "-idc", "--", item.path, fixed .. "/" }
    end
    local result, err = run(args, options)
    dirfleet.app.refresh()
    if fixed and #(dirfleet.fs.read_dir(fixed) or {}) == 0 then
      dirfleet.ops.trash(fixed)
      fixed = nil
    end
    if not result or not result.ok then
      return { error = rar.reason(result, err, values.password) }
    end
    if fixed then
      dirfleet.app.select(fixed)
    end
    if values.tool == "test" then
      dirfleet.notify(item.name .. " is fine", "success")
    elseif values.tool == "find" or values.tool == "custom" then
      -- The end, where rar puts its results.
      local said = result.stdout:gsub("[^\n]*\b", ""):gsub("^%s+", ""):gsub("%s+$", "")
      dirfleet.notify(#said > 600 and "…" .. said:sub(-600) or said ~= "" and said or "Done", "info")
    end
  end,
}

return M
