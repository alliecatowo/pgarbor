#!/bin/sh
set -eu
cd "$(dirname "$0")/../dashboard"
npm ci --ignore-scripts --include=dev --no-audit --no-fund
./node_modules/.bin/esbuild editor.js --bundle --format=esm --minify --outfile=../site/public/editor.js
