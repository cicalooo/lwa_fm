-- The programs that read and write archives, and how to ask each of them.

local M = {}

--- The formats "Compress…" offers, the most widely readable first.
M.formats = {
  { value = "zip", label = "ZIP", ext = "zip" },
  { value = "7z", label = "7z (smaller)", ext = "7z" },
  { value = "gz", label = "tar.gz", ext = "tar.gz" },
  { value = "xz", label = "tar.xz (smaller)", ext = "tar.xz" },
  { value = "zst", label = "tar.zst (fast)", ext = "tar.zst" },
}

--- The name of an archive without its extension, or nil for a single
--- compressed file, which isn't an archive.
---@return string?
function M.stem(name)
  local lower = name:lower()
  for _, ext in ipairs({ "gz", "bz2", "xz", "zst" }) do
    if lower:sub(-(#ext + 5)) == ".tar." .. ext then
      return name:sub(1, -(#ext + 6))
    end
    if lower:sub(-(#ext + 1)) == "." .. ext then
      return nil
    end
  end
  -- "photos.part1.rar" is "photos".
  return (name:gsub("%.[^.]+$", ""):gsub("%.[Pp][Aa][Rr][Tt]%d+$", ""))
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

--- The one item everything in an archive is in, if there is one, from the
--- list of its contents.
---@param entries string[]
---@return string?
function M.single_root(entries)
  local root
  for _, entry in ipairs(entries) do
    local path = entry:gsub("\\", "/"):gsub("^%./", "")
    local first = path:match("^([^/]+)")
    if first then
      if root and root ~= first then
        return nil
      end
      root = first
    end
  end
  -- Not a place outside the folder.
  if root == ".." or root == "." then
    return nil
  end
  return root
end

--- `name` as an argument no program takes for an option or a list of files.
local function plain(name)
  return name:match("^[-@]") and "./" .. name or name
end

---@class Tool
---@field cmd string
---@field probe string[] Arguments that only succeed when this is that program.
---@field expect string? What the answer has to contain.
---@field reads table<string, boolean>? The extensions it reads, when not all.
---@field passwords boolean? It asks for a password, which it reads from stdin.
---@field percent boolean? It prints how far it is.
---@field list fun(archive: string, password: string?): string[]
---@field entries fun(lines: string[]): string[]
---@field extract fun(archive: string, folder: string, password: string?): string[]
---@field pack (fun(archive: string, names: string[], format: string, level: string?, password: string?): string[]?)?

--- For programs that list one name per line.
local function lines(all)
  return all
end

local tar_flags = {
  zip = { "--format", "zip", "-cf" },
  ["7z"] = { "--format", "7zip", "-cf" },
  gz = { "-czf" },
  -- On every core, or it takes ages.
  xz = { "--options", "xz:threads=0", "-cJf" },
  zst = { "--zstd", "-cf" },
}

--- The number a program takes for a level; none for the usual one.
local function level_number(level, format)
  if level == "fast" then
    return 1
  elseif level == "best" then
    return format == "zst" and 19 or 9
  end
end

local function with_names(args, archive, names)
  local all = { table.unpack(args) }
  all[#all + 1] = archive
  for _, name in ipairs(names) do
    all[#all + 1] = plain(name)
  end
  return all
end

--- tar as Windows and macOS have it, which reads nearly every archive.
local function libarchive(cmd)
  return {
    cmd = cmd,
    probe = { "--version" },
    expect = "bsdtar",
    list = function(archive)
      return { "-tf", archive }
    end,
    entries = lines,
    extract = function(archive, folder)
      return { "-xf", archive, "-C", folder }
    end,
    pack = function(archive, names, format, level, password)
      if password then
        return nil
      end
      local args = { table.unpack(tar_flags[format]) }
      local number = level_number(level, format)
      if number then
        table.insert(args, 1, "compression-level=" .. number)
        table.insert(args, 1, "--options")
      end
      return with_names(args, archive, names)
    end,
  }
end

local function seven_zip(cmd)
  return {
    cmd = cmd,
    probe = { "i" },
    passwords = true,
    percent = true,
    -- Of a compressed tar it only takes off the compression.
    reads = { zip = true, ["7z"] = true, rar = true, iso = true, cab = true, jar = true, cbz = true, cbr = true },
    list = function(archive, password)
      local args = { "l", "-ba", "-slt", "--", archive }
      if not password then
        table.insert(args, 2, "-p-")
      end
      return args
    end,
    entries = function(all)
      local found = {}
      for _, line in ipairs(all) do
        found[#found + 1] = line:match("^Path = (.+)$")
      end
      return found
    end,
    extract = function(archive, folder, password)
      local args = { "x", "-y", "-bsp1", "-o" .. folder, "--", archive }
      if not password then
        -- Never ask: there is nobody to answer.
        table.insert(args, 2, "-p-")
      end
      return args
    end,
    pack = function(archive, names, format, level, password)
      if format ~= "zip" and format ~= "7z" then
        return nil
      end
      -- Links stay links, as with tar.
      local args = { "a", "-t" .. format, "-y", "-bsp1", "-snl" }
      local number = level_number(level, format)
      if number then
        args[#args + 1] = "-mx=" .. number
      end
      if password then
        args[#args + 1] = "-p"
        -- The usual encryption of ZIP files is easy to break.
        args[#args + 1] = format == "zip" and "-mem=AES256" or "-mhe=on"
      end
      return with_names(args, archive, names)
    end,
  }
end

--- RAR's own program, which reads what the others can't.
local unrar = {
  cmd = "unrar",
  probe = { "-inul" },
  passwords = true,
  percent = true,
  reads = { rar = true, cbr = true },
  list = function(archive, password)
    return { "lb", password and "-p" or "-p-", "--", archive }
  end,
  entries = lines,
  extract = function(archive, folder, password)
    return { "x", "-y", "-o-", "-idc", password and "-p" or "-p-", "--", archive, folder .. "/" }
  end,
}

local unzip = {
  cmd = "unzip",
  probe = { "-v" },
  reads = { zip = true, jar = true, cbz = true },
  list = function(archive)
    return { "-Z1", archive }
  end,
  entries = lines,
  extract = function(archive, folder)
    return { "-q", "-n", archive, "-d", folder }
  end,
}

local zip = {
  cmd = "zip",
  probe = { "-v" },
  reads = {},
  pack = function(archive, names, format, level, password)
    if format ~= "zip" or password then
      return nil
    end
    local number = level_number(level, format)
    -- "-y" keeps links as links.
    return with_names({ "-r", "-q", "-y", number and "-" .. number }, archive, names)
  end,
}

local gnu_tar = {
  cmd = "tar",
  probe = { "--version" },
  expect = "GNU tar",
  reads = {
    tar = true,
    tgz = true,
    tbz2 = true,
    txz = true,
    tzst = true,
    gz = true,
    bz2 = true,
    xz = true,
    zst = true,
  },
  list = function(archive)
    return { "--force-local", "-tf", archive }
  end,
  entries = lines,
  extract = function(archive, folder)
    return { "--force-local", "-xf", archive, "-C", folder }
  end,
  pack = function(archive, names, format, level, password)
    local program = ({ gz = "gzip", xz = "xz -T0", zst = "zstd -T0" })[format]
    if not program or password then
      return nil
    end
    local number = level_number(level, format)
    if number then
      program = program .. " -" .. number
    end
    return with_names({ "--force-local", "-I", program, "-cf" }, archive, names)
  end,
}

--- In the order they are tried: first those that use every core, take
--- passwords and say how far they are.
---@type Tool[]
M.tools = {
  unrar,
  seven_zip("7z"),
  seven_zip("7zz"),
  libarchive("bsdtar"),
  libarchive("tar"),
  gnu_tar,
  unzip,
  zip,
}

local present = {}

--- Whether the program is installed, and is the one it should be.
local function installed(index, tool)
  if present[index] == nil then
    local result = dirfleet.process.run({ cmd = tool.cmd, args = tool.probe, timeout = 10 })
    local answers = result ~= nil and result.ok
    if answers and tool.expect then
      answers = result.stdout:find(tool.expect, 1, true) ~= nil
    end
    present[index] = answers
  end
  return present[index]
end

--- The installed programs that read archives with this extension, and take a
--- password when there is one.
---@param password string?
---@return Tool[]
function M.readers(ext, password)
  local found = {}
  for index, tool in ipairs(M.tools) do
    if
      tool.extract
      and (not tool.reads or tool.reads[ext])
      and (tool.passwords or not password)
      and installed(index, tool)
    then
      found[#found + 1] = tool
    end
  end
  return found
end

--- The installed programs that write this format, with their arguments.
---@param level "fast"|"normal"|"best"|nil
---@param password string?
---@return { cmd: string, args: string[], percent: boolean? }[]
function M.writers(archive, names, format, level, password)
  local found = {}
  for index, tool in ipairs(M.tools) do
    local args = tool.pack and tool.pack(archive, names, format, level, password)
    if args and installed(index, tool) then
      found[#found + 1] = { cmd = tool.cmd, args = args, percent = tool.percent }
    end
  end
  return found
end

return M
