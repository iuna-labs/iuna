#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

RELEASE_ROLLBACK_ARMED=false
RELEASE_START_HEAD=""
TAURI_CLI_VERSION="2.11.5"
# Taken out of the environment at once, so no build, test or install step this script runs can see
# them; only the bundler and the update signer get the key and its password, below.
UPDATE_SIGNING_KEY_PASSWORD="${TAURI_SIGNING_PRIVATE_KEY_PASSWORD-}"
unset TAURI_SIGNING_PRIVATE_KEY TAURI_SIGNING_PRIVATE_KEY_PASSWORD
# Pinned by digest: the release builders compile everything that ships, so a re-pushed tag must
# not change them silently. Update both parts together.
RUST_BUILDER_IMAGE="rust:1.99.1-bookworm@sha256:e6f2cff35d0f309acf8433b4f05878ed77092602c5065cc81801177da0bb3a9c"
RELEASE_VERSION_FILES=(
  CHANGELOG.md
  Cargo.toml
  Cargo.lock
  src-tauri/Cargo.toml
  src-tauri/Cargo.lock
  src-tauri/tauri.conf.json
  README.md
)

usage() {
  echo "Usage:"
  echo "  $0 [--genesis] [--skip-long-tests] <version>"
  echo "  $0 --website-only"
  echo
  echo "Options:"
  echo "  --genesis          Start a new chain and permanently replace the node PVC"
  echo "  --skip-long-tests  Skip long-running release test suites"
  echo "  --website-only     Deploy the website from the current commit without a release"
  echo "  -h, --help         Show this help"
  echo
  echo "Examples:"
  echo "  $0 0.4.7"
  echo "  $0 --skip-long-tests 0.4.7"
  echo "  $0 --genesis 0.4.7"
  echo "  $0 --website-only"
}

# htpasswd file (bcrypt) for the admin hosts; local only, see .gitignore.
ADMIN_BASIC_AUTH_FILE="config/admin-basic-auth.local"

die() {
  echo "error: $*" >&2
  exit 1
}

require_command() {
  local command_name="$1"

  command -v "$command_name" >/dev/null 2>&1 || die "missing required command: ${command_name}"
}

docker_native_linux_platform() {
  local architecture

  # Keep rustc native to the Docker engine; cross-compile only the release binaries.
  architecture="$(docker info --format '{{.Architecture}}')" || die "could not determine Docker engine architecture"
  case "$architecture" in
    amd64|x86_64)
      printf '%s\n' linux/amd64
      ;;
    arm64|aarch64)
      printf '%s\n' linux/arm64
      ;;
    *)
      die "unsupported Docker engine architecture: ${architecture}"
      ;;
  esac
}

is_apple_silicon_macos() {
  [ "$(uname -s)" = "Darwin" ] || return 1
  [ "$(uname -m)" = "arm64" ] && return 0
  [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = "1" ]
}

confirm() {
  local prompt="$1"
  local answer

  if ! read -r -p "$prompt" answer || [[ ! "$answer" =~ ^[Yy]$ ]]; then
    return 1
  fi
}

escape_sed_replacement() {
  printf '%s' "$1" | sed -e 's/[\/&]/\\&/g'
}

replace_in_file() {
  local file="$1"
  local pattern="$2"
  local replacement="$3"
  perl -0pi -e "s|${pattern}|${replacement}|g" "$file"
}

ensure_clean_worktree() {
  require_command git

  if ! git diff --quiet || ! git diff --cached --quiet || [ -n "$(git ls-files --others --exclude-standard)" ]; then
    die "worktree is not clean; commit or stash changes before deploying or releasing"
  fi
}

ensure_head_matches_tag() {
  local tag="$1"
  local head_commit
  local tag_commit

  head_commit="$(git rev-parse HEAD)"
  tag_commit="$(git rev-parse "${tag}^{commit}")"
  [ "$head_commit" = "$tag_commit" ] || die "${tag} exists, but HEAD is not at ${tag}; checkout ${tag} before redeploying it"
}

arm_release_rollback() {
  RELEASE_START_HEAD="$(git rev-parse HEAD)"
  RELEASE_ROLLBACK_ARMED=true
  trap 'rollback_release_changes "$?"' EXIT
}

disarm_release_rollback() {
  RELEASE_ROLLBACK_ARMED=false
}

rollback_release_changes() {
  local exit_status="$1"
  local current_head

  [ "$exit_status" -ne 0 ] || return 0
  [ "$RELEASE_ROLLBACK_ARMED" = "true" ] || return 0

  current_head="$(git rev-parse HEAD 2>/dev/null || true)"
  if [ "$current_head" != "$RELEASE_START_HEAD" ]; then
    echo "WARNING: release failed after HEAD changed; version changes were not rolled back" >&2
    return 0
  fi

  if git restore --source="$RELEASE_START_HEAD" --staged --worktree -- "${RELEASE_VERSION_FILES[@]}"; then
    echo "Release failed; restored version and changelog files to $(git rev-parse --short "$RELEASE_START_HEAD")" >&2
  else
    echo "WARNING: release failed and version changes could not be restored automatically" >&2
  fi
}

ensure_tauri_cli() {
  require_command cargo

  if [ "$(cargo tauri --version 2>/dev/null || true)" != "tauri-cli ${TAURI_CLI_VERSION}" ]; then
    cargo install tauri-cli --locked --version "=${TAURI_CLI_VERSION}"
  fi
}

# Compiling runs the build scripts and proc-macros of every dependency. Those steps never have
# the signing key or its password in their environment, and the key file lives outside the
# repository, so no container that mounts the checkout can read it. Only the bundler and the
# signer, which run no third-party code, receive the key. Code running as this user on the host
# can still read the key file; a key password keeps that copy useless on its own.
# The password travels in the environment, never on a command line.
with_update_signing_key() {
  local signing_key="$1"
  local key
  shift
  key="$(cat "$signing_key")" || die "cannot read update signing key: ${signing_key}"
  TAURI_SIGNING_PRIVATE_KEY="$key" \
    TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$UPDATE_SIGNING_KEY_PASSWORD" \
    "$@"
}

sign_update_artifact() {
  local signing_key="$1"
  local artifact="$2"
  if [ -n "$UPDATE_SIGNING_KEY_PASSWORD" ]; then
    TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$UPDATE_SIGNING_KEY_PASSWORD" \
      cargo tauri signer sign -f "$signing_key" "$artifact"
  else
    cargo tauri signer sign -f "$signing_key" -p "" "$artifact"
  fi
}

update_signing_key() {
  local key="${IUNA_UPDATE_SIGNING_KEY:-${HOME}/.config/iuna/update-signing.key}"
  local resolved
  local repository
  if [ -f config/update-signing.key ]; then
    die "config/update-signing.key is inside the repository, where builds and containers can read it; move it to ${HOME}/.config/iuna/update-signing.key or set IUNA_UPDATE_SIGNING_KEY"
  fi
  [ -f "$key" ] || die "missing update signing key: ${key}; restore it from the secure release-key backup"
  resolved="$(realpath "$key")" || die "cannot resolve update signing key: ${key}"
  repository="$(pwd -P)"
  case "$resolved" in
    "$repository"/*) die "update signing key ${resolved} is inside the repository; keep it outside ${repository}" ;;
  esac
  printf '%s\n' "$resolved"
}

validate_update_public_key() {
  local configured_key
  local committed_key

  require_command jq
  configured_key="$(jq -r '.plugins.updater.pubkey' src-tauri/tauri.conf.json)"
  committed_key="$(tr -d '\r\n' < config/update-signing.key.pub)"
  [ -n "$configured_key" ] || die "desktop updater public key is empty"
  [ "$configured_key" = "$committed_key" ] || \
    die "src-tauri/tauri.conf.json updater key does not match config/update-signing.key.pub"
}

clear_nsis_installers() {
  local nsis_dir="$1"

  mkdir -p "$nsis_dir"
  find "$nsis_dir" -maxdepth 1 -type f -name '*-setup.exe' -delete
}

versioned_nsis_installer() {
  local nsis_dir="$1"
  local version="$2"
  local installer="${nsis_dir}/iuna_${version}_x64-setup.exe"

  [ -f "$installer" ] || die "Windows installer for version ${version} was not produced at ${installer}"
  printf '%s\n' "$installer"
}

run_release_tests() {
  local skip_long_tests="$1"

  require_command cargo
  require_command node

  ./scripts/check-dependencies.sh
  cargo test --locked --all-targets --all-features
  cargo clippy --locked --all-targets --all-features -- -D warnings
  cargo test --locked --manifest-path src-tauri/Cargo.toml
  cargo clippy --locked --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
  node --test tests/*.test.cjs

  if [ "$skip_long_tests" = "true" ]; then
    echo "WARNING: skipping the live three-node TCP end-to-end test"
    return 0
  fi

  ./e2e/iuna_e2e.py tcp
}

update_versions() {
  local version="$1"

  require_command cargo
  require_command perl

  replace_in_file Cargo.toml '(\[package\]\nname = "iuna"\nversion = ")[^"]+' "\${1}${version}"
  replace_in_file src-tauri/Cargo.toml '(\[package\]\nname = "iuna-desktop"\nversion = ")[^"]+' "\${1}${version}"
  replace_in_file src-tauri/tauri.conf.json '("version": ")[^"]+' "\${1}${version}"
  replace_in_file README.md 'downloads/iuna-v[0-9]+\.[0-9]+\.[0-9]+-macos-aarch64-desktop\.app\.zip' "downloads/iuna-v${version}-macos-aarch64-desktop.app.zip"
  replace_in_file README.md 'downloads/iuna-v[0-9]+\.[0-9]+\.[0-9]+-windows-x86_64-desktop-setup\.exe' "downloads/iuna-v${version}-windows-x86_64-desktop-setup.exe"

  cargo update --offline -p iuna --precise "$version"
  cargo update --offline --manifest-path src-tauri/Cargo.toml -p iuna-desktop --precise "$version"
  cargo check --locked >/dev/null
  cargo check --locked --manifest-path src-tauri/Cargo.toml >/dev/null
}

write_changelog_section() {
  local version="$1"
  local release_date="$2"
  local range="$3"
  local enforce_titles="$4"
  local output="$5"
  local subject
  local prefix
  local type
  local description
  local category
  local fragments_dir
  local commit_count=0
  local conventional_pattern='^(feat|fix|docs|refactor|perf|test|build|ci|chore|revert)(\([a-z0-9][a-z0-9._/-]*\))?!?: .+'

  fragments_dir="$(mktemp -d)"

  while IFS= read -r subject; do
    [ -n "$subject" ] || continue

    case "$subject" in
      "Release v${version}"|"Release ${version}"|"Bump version to ${version}"|\
      "Prepare v${version}"|"v${version}"|"iuna v${version}"|\
      "chore(release): release v${version}")
        continue
        ;;
    esac

    if [ "$enforce_titles" = "true" ]; then
      ./scripts/check-commit-title.sh --title "$subject" || \
        die "release commits must use Conventional Commit titles"
    fi

    if [[ "$subject" =~ $conventional_pattern ]]; then
      prefix="${subject%%:*}"
      type="${prefix%%\(*}"
      type="${type%%!*}"
      description="${subject#*: }"
      if [[ "$prefix" == *! ]]; then
        description="**Breaking:** ${description}"
      fi

      case "$type" in
        feat) category=added ;;
        fix) category=fixed ;;
        perf) category=performance ;;
        refactor) category=changed ;;
        docs) category=documentation ;;
        test) category=tests ;;
        build) category=build ;;
        ci) category=ci ;;
        chore) category=maintenance ;;
        revert) category=reverted ;;
        *) die "unsupported commit type in title: ${subject}" ;;
      esac
    else
      category=changed
      description="$subject"
    fi

    printf -- '- %s\n' "$description" >> "${fragments_dir}/${category}"
    commit_count=$((commit_count + 1))
  done < <(git log --reverse --no-merges --format='%s' "$range")

  {
    printf '## [%s] - %s\n' "$version" "$release_date"
    if [ "$commit_count" -eq 0 ]; then
      printf '\n### Changed\n\n- No notable changes recorded.\n'
    fi
    while IFS='|' read -r category heading; do
      [ -s "${fragments_dir}/${category}" ] || continue
      printf '\n### %s\n\n' "$heading"
      cat "${fragments_dir}/${category}"
    done <<'EOF'
added|Added
fixed|Fixed
changed|Changed
performance|Performance
documentation|Documentation
tests|Tests
build|Build
ci|Continuous integration
maintenance|Maintenance
reverted|Reverted
EOF
    printf '\n'
  } >> "$output"

  rm -rf "$fragments_dir"
  changelog_section_commit_count="$commit_count"
}

generate_changelog() {
  local version="${1:-}"
  local latest_tag
  local range
  local changelog_file
  local tag
  local previous_tag
  local release_date
  local i
  local section_count=0
  local tags=()

  require_command git
  require_command perl

  changelog_file="$(mktemp)"

  {
    printf '# Changelog\n\n'
    printf 'All notable changes to iuna are documented in this file. Releases are generated\n'
    printf 'from the Git history and Conventional Commit titles by `deployment.sh`.\n\n'
    printf '## [Unreleased]\n\n'
  } > "$changelog_file"

  latest_tag="$(git describe --tags --abbrev=0 2>/dev/null || true)"
  if [ -n "$version" ]; then
    if [ -n "$latest_tag" ]; then
      range="${latest_tag}..HEAD"
    else
      range="HEAD"
    fi
    write_changelog_section "$version" "$(date +%Y-%m-%d)" "$range" true "$changelog_file"
    [ "$changelog_section_commit_count" -gt 0 ] || \
      die "no commits found for changelog since ${latest_tag:-the start of the repository}"
    section_count=$((section_count + 1))
  fi

  while IFS= read -r tag; do
    [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || continue
    tags+=("$tag")
  done < <(git tag --list 'v*' --sort=v:refname)

  i=$((${#tags[@]} - 1))
  while [ "$i" -ge 0 ]; do
    tag="${tags[$i]}"
    if [ "$i" -gt 0 ]; then
      previous_tag="${tags[$((i - 1))]}"
      range="${previous_tag}..${tag}"
    else
      range="${tag}^{commit}"
    fi
    release_date="$(git for-each-ref --format='%(creatordate:short)' "refs/tags/${tag}")"
    [ -n "$release_date" ] || release_date="$(git log -1 --format='%cs' "${tag}^{commit}")"
    write_changelog_section "${tag#v}" "$release_date" "$range" false "$changelog_file"
    section_count=$((section_count + 1))
    i=$((i - 1))
  done

  perl -0pi -e 's/\n+\z/\n/' "$changelog_file"
  chmod 644 "$changelog_file"
  mv "$changelog_file" CHANGELOG.md
  echo "Generated CHANGELOG.md with ${section_count} release section(s)"
}

commit_and_tag() {
  local version="$1"
  local tag="v${version}"

  require_command git

  git add "${RELEASE_VERSION_FILES[@]}"
  git commit -m "chore(release): release ${tag}"
  git tag -a "$tag" -m "Release ${tag}"
}

# Runs only after a successful deploy, so one failed push must not stop the others. The release
# tag goes first and alone: other local tags stay local. The branch is pushed by name, so it needs
# no upstream; a detached HEAD (redeploying a checked-out tag) has no branch to push. A failure
# still fails the script, listing the pushes to run by hand.
push_to_remote() {
  local tag="${1:-}"
  local remote="${IUNA_GIT_REMOTE:-origin}"
  local failed=()
  local branch

  require_command git

  if [ -n "$tag" ]; then
    git push "$remote" "refs/tags/${tag}" || failed+=("git push ${remote} refs/tags/${tag}")
  fi
  if branch="$(git symbolic-ref --quiet --short HEAD)"; then
    git push "$remote" "HEAD:refs/heads/${branch}" \
      || failed+=("git push ${remote} HEAD:refs/heads/${branch}")
  else
    echo "HEAD is detached; skipping branch push"
  fi
  if [ "${#failed[@]}" -gt 0 ]; then
    echo "error: deployed, but these pushes failed; run them by hand:" >&2
    printf '  %s\n' "${failed[@]}" >&2
    return 1
  fi
}

build_macos_desktop_if_possible() {
  local version="$1"
  local artifact="downloads/iuna-v${version}-macos-aarch64-desktop.app.zip"

  [ -f "$artifact" ] \
    && [ -f "downloads/iuna-v${version}-macos-aarch64-desktop-update.app.tar.gz" ] \
    && [ -f "downloads/iuna-v${version}-macos-aarch64-desktop-update.app.tar.gz.sig" ] \
    && return 0
  [ "$(uname -s)" = "Darwin" ] || return 0
  is_apple_silicon_macos || die "macOS desktop artifact requires Apple silicon; expected ${artifact}"

  require_command codesign
  require_command ditto
  require_command rustup
  ensure_tauri_cli
  local signing_key
  signing_key="$(update_signing_key)"
  rustup target add aarch64-apple-darwin
  cargo build --release --locked --target aarch64-apple-darwin
  mkdir -p src-tauri/binaries downloads
  cp target/aarch64-apple-darwin/release/iuna src-tauri/binaries/iuna-sidecar-aarch64-apple-darwin
  chmod +x src-tauri/binaries/iuna-sidecar-aarch64-apple-darwin
  (cd src-tauri && \
    cargo tauri build --target aarch64-apple-darwin --no-bundle && \
    with_update_signing_key "$signing_key" \
      cargo tauri bundle --target aarch64-apple-darwin --bundles app)

  local app="src-tauri/target/aarch64-apple-darwin/release/bundle/macos/iuna.app"
  local updater_archive="${app}.tar.gz"
  codesign --verify --deep --strict --verbose=4 "$app"
  [ -f "$updater_archive" ] || die "missing macOS updater archive: ${updater_archive}"
  [ -f "${updater_archive}.sig" ] || die "missing macOS updater signature: ${updater_archive}.sig"
  ditto -c -k --keepParent "$app" "$artifact"
  cp "$updater_archive" "downloads/iuna-v${version}-macos-aarch64-desktop-update.app.tar.gz"
  cp "${updater_archive}.sig" "downloads/iuna-v${version}-macos-aarch64-desktop-update.app.tar.gz.sig"
}

build_windows_desktop_if_possible() {
  local version="$1"
  local artifact="downloads/iuna-v${version}-windows-x86_64-desktop-setup.exe"

  [ -f "$artifact" ] && [ -f "${artifact}.sig" ] && return 0
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*) ;;
    *) return 0 ;;
  esac

  ensure_tauri_cli
  local signing_key
  signing_key="$(update_signing_key)"
  cargo build --release --locked
  mkdir -p src-tauri/binaries downloads
  cp target/release/iuna.exe src-tauri/binaries/iuna-sidecar-x86_64-pc-windows-msvc.exe
  local nsis_dir="src-tauri/target/release/bundle/nsis"
  clear_nsis_installers "$nsis_dir"
  (cd src-tauri && \
    cargo tauri build --no-bundle && \
    with_update_signing_key "$signing_key" cargo tauri bundle --bundles nsis)

  local installer
  installer="$(versioned_nsis_installer "$nsis_dir" "$version")"
  cp "$installer" "$artifact"
  [ -f "${installer}.sig" ] || die "missing Windows updater signature: ${installer}.sig"
  cp "${installer}.sig" "${artifact}.sig"
}

build_windows_desktop_in_docker_if_possible() {
  local version="$1"
  local artifact="downloads/iuna-v${version}-windows-x86_64-desktop-setup.exe"
  local builder_platform
  local builder_arch
  local signing_key

  [ -f "$artifact" ] && [ -f "${artifact}.sig" ] && return 0
  command -v docker >/dev/null 2>&1 || return 0

  builder_platform="$(docker_native_linux_platform)"
  builder_arch="${builder_platform#linux/}"
  signing_key="$(update_signing_key)"

  mkdir -p downloads
  docker run --rm --pull=always --platform="$builder_platform" \
    -e "IUNA_VERSION=${version}" \
    -e "HOST_UID=$(id -u)" \
    -e "HOST_GID=$(id -g)" \
    -e "TAURI_CLI_VERSION=${TAURI_CLI_VERSION}" \
    -v iuna-windows-cargo-registry:/usr/local/cargo/registry \
    -v iuna-windows-cargo-git:/usr/local/cargo/git \
    -v iuna-windows-root-cache:/root/.cache \
    -v "iuna-windows-${builder_arch}-target:/work/iuna/target" \
    -v "iuna-windows-${builder_arch}-tauri-target:/work/iuna/src-tauri/target" \
    -v "$(pwd):/src/iuna:ro" \
    -v "$(pwd)/downloads:/out" \
    "$RUST_BUILDER_IMAGE" \
    bash -c '
      set -euo pipefail

      apt-get update
      # The Linux-hosted Tauri CLI inspects enabled tray features while preparing
      # bundle settings, even when cargo-xwin targets a Windows NSIS installer.
      apt-get install -y --no-install-recommends \
        clang \
        libayatana-appindicator3-dev \
        lld \
        llvm \
        nsis \
        pkg-config
      rm -rf /var/lib/apt/lists/*
      cargo install --locked cargo-xwin --version 0.19.2
      cargo install --locked tauri-cli --version "=${TAURI_CLI_VERSION}"

      nsis_utils_path=/root/.cache/tauri/NSIS/Plugins/x86-unicode/additional/nsis_tauri_utils.dll
      mkdir -p "$(dirname "$nsis_utils_path")"
      if [ ! -f "$nsis_utils_path" ]; then
        curl --fail --location --retry 8 --retry-all-errors --retry-delay 3 \
          --output "$nsis_utils_path" \
          https://github.com/tauri-apps/nsis-tauri-utils/releases/download/nsis_tauri_utils-v0.5.3/nsis_tauri_utils.dll
        echo "75197fee3c6a814fe035788d1c34ead39349b860  $nsis_utils_path" | sha1sum -c -
      fi

      mkdir -p /work/iuna
      tar -C /src/iuna \
        --exclude=./target \
        --exclude=./src-tauri/target \
        --exclude=./src-tauri/binaries \
        --exclude=./.agents \
        --exclude=./.codex \
        -cf - . | tar -C /work/iuna -xf -

      cd /work/iuna
      # Cargo uses this root toolchain for the root and src-tauri manifests.
      # Resolve it only after entering the extracted repository; the base image has
      # a different default toolchain.
      repo_toolchain="$(rustup show active-toolchain)"
      repo_toolchain="${repo_toolchain%% *}"
      rustup target add --toolchain "$repo_toolchain" x86_64-pc-windows-msvc
      cargo xwin build --release --locked --target x86_64-pc-windows-msvc
      mkdir -p src-tauri/binaries
      cp target/x86_64-pc-windows-msvc/release/iuna.exe src-tauri/binaries/iuna-sidecar-x86_64-pc-windows-msvc.exe

      cd src-tauri
      nsis_dir=target/x86_64-pc-windows-msvc/release/bundle/nsis
      mkdir -p "$nsis_dir"
      find "$nsis_dir" -maxdepth 1 -type f -name "*-setup.exe" -delete
      # The container never sees the update signing key; the host signs the installer below.
      cargo tauri build --runner cargo-xwin --target x86_64-pc-windows-msvc --bundles nsis \
        --config '"'"'{"bundle":{"createUpdaterArtifacts":false}}'"'"'

      installer="${nsis_dir}/iuna_${IUNA_VERSION}_x64-setup.exe"
      [ -f "$installer" ] || { echo "Windows installer for version ${IUNA_VERSION} was not produced at ${installer}" >&2; exit 1; }
      cp "$installer" "/out/iuna-v${IUNA_VERSION}-windows-x86_64-desktop-setup.exe"
      chown "${HOST_UID}:${HOST_GID}" "/out/iuna-v${IUNA_VERSION}-windows-x86_64-desktop-setup.exe"
    '
  ensure_tauri_cli
  sign_update_artifact "$signing_key" "$artifact"
}

require_desktop_artifacts() {
  local version="$1"
  local macos_artifact="downloads/iuna-v${version}-macos-aarch64-desktop.app.zip"
  local windows_artifact="downloads/iuna-v${version}-windows-x86_64-desktop-setup.exe"

  [ -f "$macos_artifact" ] || die "missing ${macos_artifact}"
  [ -f "$windows_artifact" ] || die "missing ${windows_artifact}"
}

build_linux_cli_archives() {
  local version="$1"
  local tag="v${version}"
  local linux_x86_64_package="iuna-${tag}-linux-x86_64"
  local linux_aarch64_package="iuna-${tag}-linux-aarch64"
  local builder_platform

  mkdir -p .docker-build downloads
  [ -f "downloads/${linux_x86_64_package}.tar.gz" ] \
    && [ -f "downloads/${linux_aarch64_package}.tar.gz" ] \
    && [ -f .docker-build/iuna-node-linux-x86_64 ] \
    && return 0

  require_command docker
  builder_platform="$(docker_native_linux_platform)"

  docker run --rm --pull=always --platform="$builder_platform" \
    -e "IUNA_VERSION=${version}" \
    -e "HOST_UID=$(id -u)" \
    -e "HOST_GID=$(id -g)" \
    -v "$(pwd):/src/iuna:ro" \
    -v "$(pwd)/downloads:/out" \
    -v "$(pwd)/.docker-build:/node-out" \
    "$RUST_BUILDER_IMAGE" \
    bash -c '
      set -euo pipefail

      apt-get update
      case "$(uname -m)" in
        x86_64)
          apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross
          ;;
        aarch64|arm64)
          apt-get install -y --no-install-recommends gcc-x86-64-linux-gnu libc6-dev-amd64-cross
          ;;
        *)
          echo "unsupported Linux builder architecture: $(uname -m)" >&2
          exit 1
          ;;
      esac
      rm -rf /var/lib/apt/lists/*
      mkdir -p /work/iuna
      tar -C /src/iuna \
        --exclude=./target \
        --exclude=./src-tauri/target \
        --exclude=./src-tauri/binaries \
        --exclude=./.agents \
        --exclude=./.codex \
        --exclude=./.docker-build \
        -cf - . | tar -C /work/iuna -xf -

      cd /work/iuna
      # Resolve the repository toolchain after entering the extracted checkout so
      # the target libraries are installed for the same rustc Cargo will invoke.
      repo_toolchain="$(rustup show active-toolchain)"
      repo_toolchain="${repo_toolchain%% *}"
      rustup target add --toolchain "$repo_toolchain" \
        aarch64-unknown-linux-gnu \
        x86_64-unknown-linux-gnu
      CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
      AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar \
      CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
      cargo build --release --locked --target aarch64-unknown-linux-gnu
      CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
      AR_x86_64_unknown_linux_gnu=x86_64-linux-gnu-ar \
      CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
      cargo build --release --locked --target x86_64-unknown-linux-gnu

      tag="v${IUNA_VERSION}"
      linux_x86_64_package="iuna-${tag}-linux-x86_64"
      linux_aarch64_package="iuna-${tag}-linux-aarch64"
      mkdir -p "/tmp/site/${linux_x86_64_package}" "/tmp/site/${linux_aarch64_package}"
      cp target/x86_64-unknown-linux-gnu/release/iuna "/tmp/site/${linux_x86_64_package}/"
      cp target/aarch64-unknown-linux-gnu/release/iuna "/tmp/site/${linux_aarch64_package}/"
      cp target/x86_64-unknown-linux-gnu/release/iuna /node-out/iuna-node-linux-x86_64
      cp README.md LICENSE "/tmp/site/${linux_x86_64_package}/"
      cp README.md LICENSE "/tmp/site/${linux_aarch64_package}/"
      tar -C /tmp/site -czf "/out/${linux_x86_64_package}.tar.gz" "${linux_x86_64_package}"
      tar -C /tmp/site -czf "/out/${linux_aarch64_package}.tar.gz" "${linux_aarch64_package}"
      chown "${HOST_UID}:${HOST_GID}" "/out/${linux_x86_64_package}.tar.gz" "/out/${linux_aarch64_package}.tar.gz" /node-out/iuna-node-linux-x86_64
    '
}

sign_cli_archives() {
  local version="$1"
  local signing_key
  local artifact

  ensure_tauri_cli
  signing_key="$(update_signing_key)"
  for artifact in \
    "downloads/iuna-v${version}-linux-x86_64.tar.gz" \
    "downloads/iuna-v${version}-linux-aarch64.tar.gz"; do
    [ -f "$artifact" ] || die "missing CLI update artifact: ${artifact}"
    sign_update_artifact "$signing_key" "$artifact"
  done
}

file_sha256() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  else
    shasum -a 256 "$file" | awk '{print $1}'
  fi
}

write_release_metadata() {
  local version="$1"
  local base="https://getiuna.org/downloads"
  local linux_x86="iuna-v${version}-linux-x86_64.tar.gz"
  local linux_arm="iuna-v${version}-linux-aarch64.tar.gz"
  local mac="iuna-v${version}-macos-aarch64-desktop-update.app.tar.gz"
  local windows="iuna-v${version}-windows-x86_64-desktop-setup.exe"

  require_command jq
  for file in "$linux_x86" "$linux_arm" "$mac" "$windows"; do
    [ -f "downloads/$file" ] || die "missing release artifact: downloads/${file}"
    [ -f "downloads/${file}.sig" ] || die "missing release signature: downloads/${file}.sig"
  done

  jq -n \
    --arg tag "v${version}" \
    --arg version "$version" \
    --arg url "${base}/" \
    --arg linux_x86_url "${base}/${linux_x86}" \
    --arg linux_x86_sha "$(file_sha256 "downloads/$linux_x86")" \
    --rawfile linux_x86_sig "downloads/${linux_x86}.sig" \
    --arg linux_arm_url "${base}/${linux_arm}" \
    --arg linux_arm_sha "$(file_sha256 "downloads/$linux_arm")" \
    --rawfile linux_arm_sig "downloads/${linux_arm}.sig" \
    '{tag: $tag, version: $version, url: $url, artifacts: {
      "linux-x86_64": {url: $linux_x86_url, sha256: $linux_x86_sha, signature: $linux_x86_sig},
      "linux-aarch64": {url: $linux_arm_url, sha256: $linux_arm_sha, signature: $linux_arm_sig}
    }}' > downloads/latest.json

  mkdir -p downloads/desktop
  jq -n \
    --arg version "$version" \
    --arg mac_url "${base}/${mac}" \
    --rawfile mac_sig "downloads/${mac}.sig" \
    --arg windows_url "${base}/${windows}" \
    --rawfile windows_sig "downloads/${windows}.sig" \
    '{version: $version, platforms: {
      "darwin-aarch64": {url: $mac_url, signature: $mac_sig},
      "windows-x86_64": {url: $windows_url, signature: $windows_sig}
    }}' > downloads/desktop/latest.json
}

write_download_checksums() {
  (
    cd downloads
    rm -f SHA256SUMS

    local files=()
    local file
    for file in *; do
      [ -f "$file" ] || continue
      case "$file" in
        .gitkeep|index.html|SHA256SUMS) continue ;;
      esac
      files+=("$file")
    done

    [ "${#files[@]}" -gt 0 ] || return 0
    if command -v sha256sum >/dev/null 2>&1; then
      sha256sum "${files[@]}" > SHA256SUMS
    else
      for file in "${files[@]}"; do
        shasum -a 256 "$file" | awk "{print \$1 \"  \" \$2}"
      done > SHA256SUMS
    fi
  )
}

# Whether version $1 is lower than version $2, comparing each part as a number.
version_lt() {
  local IFS=.
  local -a left=($1) right=($2)
  local part
  for part in 0 1 2; do
    ((10#${left[part]} < 10#${right[part]})) && return 0
    ((10#${left[part]} > 10#${right[part]})) && return 1
  done
  return 1
}

# Runs only after a successful deployment, so a failed one keeps the previous artifacts. The site
# image built next therefore still carries the release before it, next to its own. Newer releases
# stay, so redeploying an older tag does not delete them.
prune_old_downloads() {
  local version="$1"
  local file
  local file_version
  local removed=0

  for file in downloads/iuna-v*; do
    [ -f "$file" ] || continue
    file_version="${file#downloads/iuna-v}"
    file_version="${file_version%%-*}"
    [[ "$file_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || continue
    version_lt "$file_version" "$version" || continue
    rm -f "$file"
    removed=$((removed + 1))
  done
  write_download_checksums
  echo "Removed ${removed} download artifact(s) older than v${version}"
}

build_versions() {
  local version="$1"

  mkdir -p downloads
  validate_update_public_key
  build_linux_cli_archives "$version"
  build_macos_desktop_if_possible "$version"
  build_windows_desktop_if_possible "$version"
  build_windows_desktop_in_docker_if_possible "$version"
  require_desktop_artifacts "$version"
  sign_cli_archives "$version"
  write_release_metadata "$version"
  write_download_checksums
}

build_docker_image() {
  local version="$1"
  local www_image="${IUNA_WWW_IMAGE:-iuna-www:v${version}}"
  local node_image="${IUNA_NODE_IMAGE:-iuna-node:v${version}}"

  require_command docker

  [ -f .docker-build/iuna-node-linux-x86_64 ] || die "missing .docker-build/iuna-node-linux-x86_64; run build_versions first"

  docker build --platform=linux/amd64 --progress=plain -t "$www_image" .
  docker build --platform=linux/amd64 --progress=plain -t "$node_image" -f Dockerfile.node .
  echo "Built Docker images: ${www_image}, ${node_image}"
}

website_image_for_head() {
  local commit

  require_command git
  commit="$(git rev-parse --short=12 HEAD)"
  printf '%s\n' "${IUNA_WWW_IMAGE:-iuna-www:git-${commit}}"
}

build_website_image() {
  local image="$1"

  require_command docker
  docker build --platform=linux/amd64 --progress=plain -t "$image" .
  echo "Built website image: ${image}"
}

import_image_to_k3s() {
  local image="$1"
  local tmp_folder="$2"
  local remote_host="${IUNA_DEPLOY_HOST:-root@jhx.app}"
  local remote_file="${image//[:\/]/_}.tar"
  local image_file="${tmp_folder}/${remote_file}"

  require_command docker
  require_command scp
  require_command ssh

  docker save "$image" -o "$image_file"
  scp "$image_file" "${remote_host}:~/"
  ssh "$remote_host" "sudo k3s ctr -n k8s.io images import ~/${remote_file} && rm ~/${remote_file}"
}

deploy_website_image() {
  local image="$1"
  local kubectl_context="${IUNA_KUBECTL_CONTEXT:-jhx-app}"
  local tmp_folder

  require_command kubectl

  tmp_folder="$(mktemp -d)"
  trap 'rm -rf "${tmp_folder:-}"; trap - RETURN' RETURN

  import_image_to_k3s "$image" "$tmp_folder"
  kubectl --context "$kubectl_context" -n iuna set image deployment/www "iuna-www=${image}"
  kubectl --context "$kubectl_context" -n iuna rollout restart deployment/www
  kubectl --context "$kubectl_context" -n iuna rollout status deployment/www
}

render_manifest() {
  local www_image="$1"
  local node_image="$2"
  local node_pvc="$3"
  local output="$4"
  local local_allowlist_file="config/admin-ip-allowlist.local"
  local allowlist_entry
  local allowlist_entry_count=0
  local escaped_www_image
  local escaped_node_image
  local escaped_node_pvc

  escaped_www_image="$(escape_sed_replacement "$www_image")"
  escaped_node_image="$(escape_sed_replacement "$node_image")"
  escaped_node_pvc="$(escape_sed_replacement "$node_pvc")"

  [ -f "$local_allowlist_file" ] || die "missing local admin allowlist: ${local_allowlist_file}"
  while IFS= read -r allowlist_entry || [ -n "$allowlist_entry" ]; do
    allowlist_entry="${allowlist_entry%%#*}"
    allowlist_entry="${allowlist_entry//[[:space:]]/}"
    [ -z "$allowlist_entry" ] && continue
    [[ "$allowlist_entry" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}/(3[0-2]|[12]?[0-9])$ ]] || \
      die "invalid CIDR in ${local_allowlist_file}: ${allowlist_entry}"
    allowlist_entry_count=$((allowlist_entry_count + 1))
  done < "$local_allowlist_file"
  [ "$allowlist_entry_count" -gt 0 ] || die "local admin allowlist is empty: ${local_allowlist_file}"

  sed \
    -e "s|\${IUNA_WWW_IMAGE}|${escaped_www_image}|g" \
    -e "s|\${IUNA_NODE_IMAGE}|${escaped_node_image}|g" \
    -e "s|\${IUNA_NODE_PVC}|${escaped_node_pvc}|g" \
    config/deployment.yml | awk \
      -v local_allowlist_file="$local_allowlist_file" \
      '
      $0 == "${IUNA_ADMIN_IP_ALLOWLIST_LOCAL}" {
        while ((getline entry < local_allowlist_file) > 0) {
          sub(/#.*/, "", entry)
          gsub(/[[:space:]]/, "", entry)
          if (entry != "") print "      - " entry
        }
        close(local_allowlist_file)
        next
      }
      { print }
    ' > "$output"
}

check_admin_basic_auth() {
  local local_basic_auth_file="$1"
  local basic_auth_entry
  local basic_auth_entry_count=0

  require_command htpasswd
  [ -f "$local_basic_auth_file" ] || \
    die "missing local admin credentials: ${local_basic_auth_file} (create it with: htpasswd -cB ${local_basic_auth_file} USER)"
  while IFS= read -r basic_auth_entry || [ -n "$basic_auth_entry" ]; do
    [ -z "$basic_auth_entry" ] && continue
    [[ "$basic_auth_entry" =~ ^[^:[:space:]]+:\$2[aby]\$[0-9]{2}\$[./A-Za-z0-9]{53}$ ]] || \
      die "invalid entry in ${local_basic_auth_file}: expected USER:BCRYPT_HASH from htpasswd -B"
    # htpasswd stores an empty password when its prompt gets no terminal input.
    ! htpasswd -vb "$local_basic_auth_file" "${basic_auth_entry%%:*}" '' >/dev/null 2>&1 || \
      die "empty password for ${basic_auth_entry%%:*} in ${local_basic_auth_file}"
    basic_auth_entry_count=$((basic_auth_entry_count + 1))
  done < "$local_basic_auth_file"
  [ "$basic_auth_entry_count" -gt 0 ] || die "local admin credentials are empty: ${local_basic_auth_file}"
}

apply_admin_basic_auth() {
  local kubectl_context="$1"
  local local_basic_auth_file="$2"

  # Piped into apply so the hashes never land in a temporary manifest.
  kubectl --context "$kubectl_context" -n iuna create secret generic iuna-admin-basic-auth \
    --from-file=users="$local_basic_auth_file" --dry-run=client -o yaml | \
    kubectl --context "$kubectl_context" apply -f -
}

deploy_docker_image() {
  local version="$1"
  local genesis="$2"
  local www_image="${IUNA_WWW_IMAGE:-iuna-www:v${version}}"
  local node_image="${IUNA_NODE_IMAGE:-iuna-node:v${version}}"
  local node_pvc="local-path-db-pvc"
  local kubectl_context="${IUNA_KUBECTL_CONTEXT:-jhx-app}"
  local tmp_folder

  require_command kubectl
  check_admin_basic_auth "$ADMIN_BASIC_AUTH_FILE"

  tmp_folder="$(mktemp -d)"
  trap 'rm -rf "${tmp_folder:-}"; trap - RETURN' RETURN

  import_image_to_k3s "$www_image" "$tmp_folder"
  import_image_to_k3s "$node_image" "$tmp_folder"
  render_manifest "$www_image" "$node_image" "$node_pvc" "${tmp_folder}/deployment.yml"
  kubectl --context "$kubectl_context" apply -f config/traefik.yml
  apply_admin_basic_auth "$kubectl_context" "$ADMIN_BASIC_AUTH_FILE"

  if [ "$genesis" = "true" ]; then
    echo "WARNING: the existing chain is about to be permanently deleted."
    echo "Kubernetes context: ${kubectl_context}"
    echo "Namespace: iuna"
    echo "PVC: ${node_pvc}"
    if ! confirm "Are you absolutely sure? (Y/N) "; then
      echo "Deployment aborted; the existing node and PVC were not deleted"
      exit 1
    fi
    echo "Deleting the existing node and PVC ${node_pvc}"
    kubectl --context "$kubectl_context" -n iuna delete deployment node --ignore-not-found --wait=true
    kubectl --context "$kubectl_context" -n iuna delete pvc "$node_pvc" --ignore-not-found --wait=true
  fi

  local current_www_selector
  current_www_selector="$(kubectl --context "$kubectl_context" -n iuna get deployment www -o jsonpath='{.spec.selector.matchLabels.app}' 2>/dev/null || true)"
  if [ -n "$current_www_selector" ] && [ "$current_www_selector" != "iuna-www" ]; then
    kubectl --context "$kubectl_context" -n iuna delete deployment www --wait=true
  fi

  kubectl --context "$kubectl_context" apply -f "${tmp_folder}/deployment.yml"
  kubectl --context "$kubectl_context" -n iuna rollout restart deployment/www deployment/node deployment/node-testnet
  kubectl --context "$kubectl_context" -n iuna rollout status deployment/www
  kubectl --context "$kubectl_context" -n iuna rollout status deployment/node
  kubectl --context "$kubectl_context" -n iuna rollout status deployment/node-testnet

}

main() {
  local genesis=false
  local skip_long_tests=false
  local website_only=false
  local version=""

  while [ "$#" -gt 0 ]; do
    case "$1" in
      --genesis)
        [ "$genesis" = "false" ] || die "--genesis may only be specified once"
        genesis=true
        ;;
      --skip-long-tests)
        [ "$skip_long_tests" = "false" ] || die "--skip-long-tests may only be specified once"
        skip_long_tests=true
        ;;
      --website-only)
        [ "$website_only" = "false" ] || die "--website-only may only be specified once"
        website_only=true
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      -*)
        die "unknown option: $1"
        ;;
      *)
        [ -z "$version" ] || { usage >&2; exit 2; }
        version="${1#v}"
        ;;
    esac
    shift
  done

  if [ "$website_only" = "true" ]; then
    [ -z "$version" ] || die "--website-only does not accept a version"
    [ "$genesis" = "false" ] || die "--website-only cannot be combined with --genesis"
    [ "$skip_long_tests" = "false" ] || die "--website-only cannot be combined with --skip-long-tests"

    ensure_clean_worktree

    local website_image
    website_image="$(website_image_for_head)"
    echo "Website-only deployment from commit $(git rev-parse --short HEAD)"
    echo "Image: ${website_image}"
    if ! confirm "Are you sure you want to deploy the website? (y/N) "; then
      echo "Aborting deployment"
      exit 1
    fi
    build_website_image "$website_image"
    deploy_website_image "$website_image"
    push_to_remote
    exit 0
  fi

  [ -n "$version" ] || { usage >&2; exit 2; }
  [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "version must look like 0.2.48"

  ensure_clean_worktree
  check_admin_basic_auth "$ADMIN_BASIC_AUTH_FILE"

  if [ "$genesis" = "true" ]; then
    echo "WARNING: this starts a new chain with a fresh PVC."
    echo "The existing chain in PVC local-path-db-pvc will be PERMANENTLY DELETED."
    echo "An empty PVC will then be created with the same permanent name."
    if ! confirm "Are you sure? (Y/N) "; then
      echo "Deployment aborted"
      exit 1
    fi
  fi

  # Check if the tag already exists; if it does, only deploy
  if git rev-parse --verify "v${version}" >/dev/null 2>&1; then
    ensure_head_matches_tag "v${version}"
    echo "Tag v${version} already exists; rebuilding Docker images and deploying"
    if [ "$genesis" != "true" ] && ! confirm "Are you sure you want to deploy v${version}? (y/N) "; then
      echo "Aborting deployment"
      exit 1
    fi
    run_release_tests "$skip_long_tests"
    build_versions "$version"
    build_docker_image "$version"
    deploy_docker_image "$version" "$genesis"
    prune_old_downloads "$version"
    push_to_remote "v${version}"
    exit 0
  fi

  arm_release_rollback
  generate_changelog "$version"
  update_versions "$version"
  run_release_tests "$skip_long_tests"
  build_versions "$version"
  commit_and_tag "$version"
  disarm_release_rollback
  build_docker_image "$version"
  deploy_docker_image "$version" "$genesis"
  prune_old_downloads "$version"
  push_to_remote "v${version}"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  main "$@"
fi
