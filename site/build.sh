#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
zola --root site check --skip-external-links
zola --root site build "$@"
cp dashboard/console.png site/public/
sh site/editor.sh
mise exec -- sh demo/build.sh
node demo/test-node.mjs
mkdir -p site/public/demo/pkg
cp demo/web/pkg/*.js demo/web/pkg/*.wasm site/public/demo/pkg/
