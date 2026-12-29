# frozen_string_literal: true

require 'json'
require 'open3'
require 'uri'

# Zero-dependency starter SDK for PGArbor wrapping the local `pgarbor --json` CLI
# and providing Wave 30 branch-routing URL helpers.
module PGArbor
  VERSION = '0.1.0.pre.alpha.5'

  class Error < StandardError
    attr_reader :exit_code, :stdout, :stderr, :sqlstate

    def initialize(message, exit_code: nil, stdout: '', stderr: '', sqlstate: nil)
      super(message)
      @exit_code = exit_code
      @stdout = stdout
      @stderr = stderr
      @sqlstate = sqlstate
    end
  end

  def self.validate_branch_name!(name)
    if !name.is_a?(String) || name.empty? || name.start_with?('-')
      raise ArgumentError, "invalid branch name: #{name.inspect}"
    end
    name.each_codepoint do |cp|
      raise ArgumentError, 'branch name contains control characters' if cp < 0x20 || cp == 0x7f
    end
    name
  end

  # Rewrite a PostgreSQL URL to route to `branch` using Wave 30 `database%40branch` syntax.
  def self.branch_url(base_url, branch)
    raise ArgumentError, 'base_url must not be empty' if !base_url.is_a?(String) || base_url.empty?

    validate_branch_name!(branch)
    without_hash, hash = base_url.split('#', 2)
    without_query, query = without_hash.split('?', 2)
    scheme_idx = without_query.index('://')
    raise ArgumentError, "invalid PostgreSQL URL: missing scheme separator '://'" unless scheme_idx

    rest = without_query[(scheme_idx + 3)..-1]
    slash_idx = rest.index('/')
    if slash_idx
      authority = without_query[0, scheme_idx + 3 + slash_idx]
      raw_db = rest[(slash_idx + 1)..-1]
    else
      authority = without_query
      raw_db = ''
    end

    decoded_db = raw_db.empty? ? 'postgres' : URI.decode_www_form_component(raw_db.gsub('+', '%2B'))
    at_idx = decoded_db.rindex('@')
    base_db = at_idx ? decoded_db[0, at_idx] : decoded_db
    base_db = 'postgres' if base_db.empty?

    encoded_db = URI.encode_www_form_component(base_db).gsub('+', '%20')
    encoded_branch = URI.encode_www_form_component(branch).gsub('+', '%20')
    out = "#{authority}/#{encoded_db}%40#{encoded_branch}"
    out = "#{out}?#{query}" unless query.nil?
    out = "#{out}##{hash}" unless hash.nil?
    out
  end

  # Handle bound to one PGArbor database file and branch.
  class DB
    attr_reader :file, :branch, :binary

    def initialize(file, branch: 'main', binary: 'pgarbor')
      raise ArgumentError, 'file must not be empty' if !file.is_a?(String) || file.empty?

      PGArbor.validate_branch_name!(branch)
      @file = file
      @branch = branch
      @binary = (binary.nil? || binary.empty?) ? 'pgarbor' : binary
      @seq_mutex = Mutex.new
      @seq = 0
    end

    def init
      run_cli('init', cli_path)
    end

    def fork(name)
      PGArbor.validate_branch_name!(name)
      run_cli('branch', 'create', name, "--from=#{@branch}", '--db', cli_path)
      self.class.new(@file, branch: name, binary: @binary)
    end

    def branches
      data = run_json('branch', 'list', '--db', cli_path)
      data['branches'] || []
    end

    def delete_branch(name)
      PGArbor.validate_branch_name!(name)
      run_cli('branch', 'delete', name, '--yes', '--db', cli_path)
      true
    end

    def diff(name, against: nil)
      PGArbor.validate_branch_name!(name)
      args = ['branch', 'diff', name, '--db', cli_path]
      if against && !against.empty?
        PGArbor.validate_branch_name!(against)
        args << "--against=#{against}"
      end
      run_json(*args)
    end

    def reset_branch(name, to:)
      PGArbor.validate_branch_name!(name)
      PGArbor.validate_branch_name!(to)
      run_cli('branch', 'reset', name, "--to-branch=#{to}", '--yes', '--db', cli_path)
      true
    end

    def query(sql)
      run_json('exec', cli_path, "--branch=#{@branch}", '--command-stdin', stdin_data: sql)
    end

    def status
      run_json('status', cli_path)
    end

    def doctor
      run_json('doctor', cli_path)
    end

    def with_ephemeral_branch(prefix: 'ephemeral')
      raise ArgumentError, 'block is required' unless block_given?

      name = next_ephemeral_name(prefix)
      scratch = fork(name)
      begin
        yield scratch
      ensure
        delete_branch(name)
      end
    end

    private

    def cli_path
      return @file if @file.start_with?('/', '\\') || @file.match?(/\A[A-Za-z]:[\\\/]/)

      "./#{@file}"
    end

    def next_ephemeral_name(prefix)
      PGArbor.validate_branch_name!(prefix)
      seq = @seq_mutex.synchronize do
        @seq += 1
        @seq
      end
      "#{prefix}-#{Process.pid}-#{seq}"
    end

    def run_cli(*args, stdin_data: nil)
      stdout, stderr, status = Open3.capture3(@binary, '--json', *args, stdin_data: stdin_data || '')
      unless status.success?
        sqlstate = nil
        msg = stderr.strip.empty? ? stdout.strip : stderr.strip
        begin
          parsed = JSON.parse(msg)
          err_obj = parsed.is_a?(Hash) ? (parsed['error'] || parsed) : nil
          if err_obj.is_a?(Hash) && (err_obj['sqlstate'] || err_obj['message'])
            sqlstate = err_obj['sqlstate']
            msg = err_obj['message'] || msg
          end
        rescue JSON::ParserError
          # Leave raw stderr/stdout message intact.
        end
        raise Error.new(msg, exit_code: status.exitstatus, stdout: stdout, stderr: stderr, sqlstate: sqlstate)
      end
      stdout
    end

    def run_json(*args, stdin_data: nil)
      raw = run_cli(*args, stdin_data: stdin_data)
      raw.strip.empty? ? {} : JSON.parse(raw)
    end
  end
end
