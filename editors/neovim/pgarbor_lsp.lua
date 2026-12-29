-- PGArbor SQL Language Server setup for Neovim (0.10+).
-- Usage:
--   require("pgarbor_lsp").setup({
--     cmd = { "pgarbor", "lsp" }, -- or pass a .pga file: { "pgarbor", "lsp", "app.pga" }
--     db = nil,                   -- optional path to a .pga file (adds --db <db>)
--     branch = nil,               -- optional branch name (adds --branch <branch>)
--   })

local M = {}

local function build_cmd(opts)
  local cmd = vim.deepcopy(opts.cmd or { "pgarbor", "lsp" })
  if opts.db and opts.db ~= "" then
    table.insert(cmd, "--db")
    table.insert(cmd, opts.db)
  end
  if opts.branch and opts.branch ~= "" then
    table.insert(cmd, "--branch")
    table.insert(cmd, opts.branch)
  end
  return cmd
end

local function find_root(fname)
  return vim.fs.root(fname, { ".pgabranch", ".git" }) or vim.fn.getcwd()
end

function M.setup(opts)
  opts = opts or {}
  local group = vim.api.nvim_create_augroup("PgarborLsp", { clear = true })
  vim.api.nvim_create_autocmd("FileType", {
    group = group,
    pattern = opts.filetypes or { "sql", "pgsql" },
    callback = function(ev)
      local fname = vim.api.nvim_buf_get_name(ev.buf)
      vim.lsp.start({
        name = "pgarbor",
        cmd = build_cmd(opts),
        root_dir = find_root(fname),
        filetypes = opts.filetypes or { "sql", "pgsql" },
      }, { bufnr = ev.buf })
    end,
  })
end

return M
