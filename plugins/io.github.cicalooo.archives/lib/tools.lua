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
  return (name:gsub("%.[^.]+$", ""))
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
---@field list fun(archive: string): string[]
---@field entries fun(stdout: string): string[]
---@field extract fun(archive: string, folder: string): string[]
---@field pack (fun(archive: string, names: string[], format: string): string[]?)?

local function lines(text)
  local found = {}
  for line in text:gmatch("[^\r\n]+") do
    found[#found + 1] = line
  end
  return found
end

local tar_flags = {
  zip = { "--format", "zip", "-cf" },
  ["7z"] = { "--format", "7zip", "-cf" },
  gz = { "-czf" },
  xz = { "-cJf" },
  zst = { "--zstd", "-cf" },
}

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
    pack = function(archive, names, format)
      return with_names(tar_flags[format], archive, names)
    end,
  }
end

local function seven_zip(cmd)
  return {
    cmd = cmd,
    probe = { "i" },
    list = function(archive)
      return { "l", "-ba", "-slt", "--", archive }
    end,
    entries = function(stdout)
      local found = {}
      for path in ("\n" .. stdout):gmatch("\nPath = ([^\r\n]+)") do
        found[#found + 1] = path
      end
      return found
    end,
    extract = function(archive, folder)
      -- Never ask: there is nobody to answer.
      return { "x", "-y", "-p-", "-o" .. folder, "--", archive }
    end,
    pack = function(archive, names, format)
      if format ~= "zip" and format ~= "7z" then
        return nil
      end
      local args = with_names({ "a", "-t" .. format, "-y" }, archive, names)
      return args
    end,
  }
end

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
  pack = function(archive, names, format)
    if format ~= "zip" then
      return nil
    end
    return with_names({ "-r", "-q" }, archive, names)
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
  pack = function(archive, names, format)
    if format == "zip" or format == "7z" then
      return nil
    end
    local args = { "--force-local", table.unpack(tar_flags[format]) }
    return with_names(args, archive, names)
  end,
}

--- In the order they are tried.
---@type Tool[]
M.tools = {
  libarchive("bsdtar"),
  libarchive("tar"),
  gnu_tar,
  seven_zip("7z"),
  seven_zip("7zz"),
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

--- The installed programs that read archives with this extension.
---@return Tool[]
function M.readers(ext)
  local found = {}
  for index, tool in ipairs(M.tools) do
    if tool.extract and (not tool.reads or tool.reads[ext]) and installed(index, tool) then
      found[#found + 1] = tool
    end
  end
  return found
end

--- The installed programs that write this format, with their arguments.
---@return { cmd: string, args: string[] }[]
function M.writers(archive, names, format)
  local found = {}
  for index, tool in ipairs(M.tools) do
    local args = tool.pack and tool.pack(archive, names, format)
    if args and installed(index, tool) then
      found[#found + 1] = { cmd = tool.cmd, args = args }
    end
  end
  return found
end

return M
