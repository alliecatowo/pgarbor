# frozen_string_literal: true

require 'pgarbor'

module PGArbor
  # RSpec helper that isolates each example on its own ephemeral copy-on-write branch.
  #
  #   RSpec.configure do |config|
  #     config.include PGArbor::RSpecHelper
  #     config.around(:each, :pgarbor_branch) do |example|
  #       with_pgarbor_branch(PGArbor::DB.new('test.pga')) { example.run }
  #     end
  #   end
  module RSpecHelper
    def pgarbor_branch
      @pgarbor_branch
    end

    def with_pgarbor_branch(base_db, prefix: 'rspec')
      base_db.with_ephemeral_branch(prefix: prefix) do |scratch|
        previous = @pgarbor_branch
        @pgarbor_branch = scratch
        begin
          yield scratch
        ensure
          @pgarbor_branch = previous
        end
      end
    end
  end
end
