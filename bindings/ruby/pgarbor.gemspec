# frozen_string_literal: true

Gem::Specification.new do |spec|
  spec.name          = 'pgarbor'
  spec.version       = '0.1.0.pre.alpha.5'
  spec.summary       = 'Zero-dependency starter Ruby SDK for PGArbor'
  spec.description   = 'CLI and branch-routing URL helpers for PGArbor, the single-file branching PostgreSQL-compatible database.'
  spec.authors       = ['PGArbor Contributors']
  spec.homepage      = 'https://github.com/alliecatowo/pgarbor'
  spec.license       = 'PolyForm-Small-Business-1.0.0'
  spec.required_ruby_version = '>= 2.6'
  spec.files         = Dir['lib/**/*.rb', 'README.md']
  spec.require_paths = ['lib']
end
