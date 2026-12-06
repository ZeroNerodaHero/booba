#!/bin/sh
# Publishes the universal app build as GitHub release v$VERSION, with the latest.json manifest
# that installed apps poll for updates.
set -eu
cd "$(dirname "$0")/.."

: "${VERSION:?}" "${GITHUB_REPOSITORY:?}"
bundle=target/universal-apple-darwin/release/bundle/macos
tag="v$VERSION"
url="https://github.com/$GITHUB_REPOSITORY/releases/download/$tag/booba.app.tar.gz"
signature=$(cat "$bundle/booba.app.tar.gz.sig")
dist=$(mktemp -d)

cat >"$dist/latest.json" <<EOF
{
  "version": "$VERSION",
  "pub_date": "$(date -u +%Y-%m-%dT%H:%M:%SZ)",
  "platforms": {
    "darwin-aarch64": { "signature": "$signature", "url": "$url" },
    "darwin-x86_64": { "signature": "$signature", "url": "$url" }
  }
}
EOF

cat >"$dist/notes.md" <<EOF
$(git log -1 --pretty=%s)

Install or reinstall:

\`\`\`sh
curl -fsSL https://raw.githubusercontent.com/$GITHUB_REPOSITORY/main/install.sh | sh
\`\`\`

Installed apps update themselves.
EOF

gh release delete "$tag" --yes --cleanup-tag 2>/dev/null || true
gh release create "$tag" "$bundle/booba.app.tar.gz" "$bundle/booba.app.tar.gz.sig" "$dist/latest.json" \
  --title "booba $VERSION" --notes-file "$dist/notes.md" --target "$(git rev-parse HEAD)" --latest
