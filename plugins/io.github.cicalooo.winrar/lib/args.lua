-- What to pass to rar for the choices in the forms. Nothing here runs it.

local M = {}

--- Splits text such as `-x"my files" -tl` into arguments, as a shell would.
---@param text string?
---@return string[]?, string? error
function M.split(text)
  local args, word, quote = {}, nil, nil
  for char in (text or ""):gmatch(".") do
    if quote then
      if char == quote then
        quote = nil
      else
        word = word .. char
      end
    elseif char == '"' or char == "'" then
      quote = char
      word = word or ""
    elseif char:match("%s") then
      args[#args + 1] = word
      word = nil
    else
      word = (word or "") .. char
    end
  end
  if quote then
    return nil, "A quote is missing"
  end
  args[#args + 1] = word
  return args
end

--- The parts of "*.tmp; *.bak".
---@return string[]
function M.masks(text)
  local masks = {}
  for mask in (text or ""):gmatch("[^;\r\n]+") do
    mask = mask:match("^%s*(.-)%s*$")
    if mask ~= "" then
      masks[#masks + 1] = mask
    end
  end
  return masks
end

local function add(args, ...)
  for _, arg in ipairs({ ... }) do
    args[#args + 1] = arg
  end
end

local function filled(value)
  return value ~= nil and value ~= ""
end

--- Always: no questions, no copyright, and names that start with @ are names.
local function start(command, password)
  -- "-p" alone reads the password from stdin, where other programs can't see
  -- it, and "-p-" never asks.
  return { command, "-y", "-idc", "-@", password }
end

---@param values table<string, any>
---@param archive string
---@param names string[]
---@param verb string "a", "u" or "f"
---@return string[]
function M.create(values, archive, names, verb)
  local locked = filled(values.password)
  local args = start(verb, locked and (values.hide_names and "-hp" or "-p") or "-p-")
  -- Links stay links, or one that leads to a folder around it never ends.
  add(args, "-ol", "-m" .. (values.level or "3"))
  if filled(values.dictionary) then
    add(args, "-md" .. values.dictionary)
  end
  if values.solid then
    add(args, "-s")
  end
  if filled(values.volume) then
    add(args, "-v" .. values.volume)
    if (values.recovery_volumes or 0) > 0 then
      add(args, "-rv" .. values.recovery_volumes)
    end
  end
  if (values.recovery or 0) > 0 then
    add(args, "-rr" .. values.recovery .. "p")
  end
  if values.sfx then
    add(args, "-sfx")
  end
  if values.lock then
    add(args, "-k")
  end
  -- The originals only go once the archive is known to be good.
  if values.test or values.trash then
    add(args, "-t")
  end
  if values.exists == "sync" then
    add(args, "-as")
  end
  for _, mask in ipairs(M.masks(values.exclude)) do
    add(args, "-x" .. mask)
  end
  add(args, table.unpack(M.split(values.extra) or {}))
  add(args, "--", archive)
  add(args, table.unpack(names))
  return args
end

---@param values table<string, any>
---@param archive string
---@param folder string
---@return string[]
function M.extract(values, archive, folder)
  local args = start(values.flat and "e" or "x", filled(values.password) and "-p" or "-p-")
  add(args, ({ skip = "-o-", replace = "-o+", rename = "-or", newer = "-u" })[values.exists] or "-o-")
  if values.keep_broken then
    add(args, "-kb")
  end
  add(args, table.unpack(M.split(values.extra) or {}))
  add(args, "--", archive)
  add(args, table.unpack(M.masks(values.only)))
  -- Without the slash it would be a file to extract.
  add(args, folder:gsub("[/\\]+$", "") .. "/")
  return args
end

--- The commands of "RAR tools…".
---@return string[]
function M.tool(values, archive)
  local tool = values.tool
  -- A comment is read from stdin in its place.
  local password = filled(values.password) and tool ~= "comment" and "-p" or "-p-"
  if tool == "custom" then
    local args = M.split(values.command) or {}
    local all = start(table.remove(args, 1), password)
    -- Switches go before the archive, everything else after it.
    local rest = {}
    for _, arg in ipairs(args) do
      add(arg:sub(1, 1) == "-" and all or rest, arg)
    end
    add(all, "--", archive, table.unpack(rest))
    return all
  end
  local command = ({
    test = "t",
    lock = "k",
    recovery = "rr" .. (values.recovery or 5) .. "p",
    volumes = "rv" .. (values.volumes or 1),
    rebuild = "rc",
    sfx = "s",
    unsfx = "s-",
    comment = "c",
    delete = "d",
    rename = "rn",
    find = "ic=" .. (values.text or ""),
  })[tool]
  local args = start(command, password)
  if tool == "comment" then
    add(args, "-z")
  end
  add(args, "--", archive)
  if tool == "delete" then
    add(args, table.unpack(M.masks(values.masks)))
  elseif tool == "rename" then
    add(args, values.from, values.to)
  end
  return args
end

--- Files in the answer of `rar lt`.
---@param lines string[]
---@return { name: string, folder: boolean, size: integer, packed: integer?, ratio: string?, modified: string?, crc: string? }[]
function M.contents(lines)
  local files, file = {}, nil
  for _, line in ipairs(lines) do
    local key, value = line:match("^%s*([%w ]-): (.*)$")
    if key == "Name" then
      file = { name = value, folder = false, size = 0 }
    elseif file and key == "Type" then
      -- "Service" is what rar keeps for itself, such as the comment.
      if value ~= "Service" then
        files[#files + 1] = file
      end
      file.folder = value == "Directory"
    elseif file and key == "Size" then
      file.size = math.tointeger(tonumber(value)) or 0
    elseif file and key == "Packed size" then
      file.packed = math.tointeger(tonumber(value))
    elseif file and key == "Ratio" then
      file.ratio = value
    elseif file and key == "mtime" then
      file.modified = value:match("^[^,]+")
    end
  end
  return files
end

--- Whether this is a later part of an archive whose first part is there too,
--- so that extracting the first one takes care of it.
---@param names string[]
function M.later_part(name, names)
  local stem, number = name:lower():match("^(.*)%.part(%d+)%.rar$")
  if not stem or tonumber(number) == 1 then
    return false
  end
  for _, other in ipairs(names) do
    local first, one = other:lower():match("^(.*)%.part(%d+)%.rar$")
    if first == stem and tonumber(one) == 1 then
      return true
    end
  end
  return false
end

--- "photos.part1.rar" is "photos".
function M.stem(name)
  return (name:gsub("%.[^.]+$", ""):gsub("%.[Pp][Aa][Rr][Tt]%d+$", ""))
end

local codes = {
  [1] = "it worked, but not for every file",
  [3] = "the archive is damaged",
  [4] = "the archive is locked against changes",
  [5] = "the disk could not be written to",
  [6] = "a file could not be opened",
  [7] = "rar doesn't know these switches",
  [8] = "there is not enough memory; try a smaller dictionary",
  [9] = "a file could not be made",
  [10] = "no files match",
  [12] = "a file could not be read",
  [13] = "this is not a RAR archive",
}

--- What went wrong, from rar's exit code and its own words.
---@param result ProcessResult?
---@param password string?
function M.reason(result, err, password)
  if not result then
    return err and err:find("not found", 1, true) and M.missing or err
  end
  if result.code == 11 then
    return filled(password) and "the password is wrong" or "it has a password"
  end
  local said = result.stderr:gsub("Enter password[^:]*:", ""):match("%S[^\r\n]*")
  local meaning = codes[result.code]
  if meaning and said then
    return meaning .. " (" .. said .. ")"
  end
  return meaning or said or "rar failed"
end

M.missing = "rar isn't installed, or its folder isn't on PATH. It comes with WinRAR, and as the package rar on Linux."

return M
