#!/usr/bin/env bash
set -euo pipefail

# BiliYTPlayer Rust Linux 打包脚本
#
# 环境变量:
#   SKIP_BUILD=1     跳过 cargo build，直接复用 rust/target/release/ 已有产物
#   JOBS=4           cargo 编译并发数（默认 4）
#   OUT_DIR=...      输出目录（默认仓库根 dist/）
#   CARGO_OFFLINE=1  给 cargo 传 --offline（无网/缓存环境用）

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
RUST_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd -P)"
REPO_ROOT="$(cd -- "$RUST_DIR/.." && pwd -P)"

SKIP_BUILD="${SKIP_BUILD:-0}"
JOBS="${JOBS:-4}"
OUT_DIR="${OUT_DIR:-$REPO_ROOT/dist}"
CARGO_OFFLINE="${CARGO_OFFLINE:-0}"

if ! [[ "$JOBS" =~ ^[0-9]+$ ]] || [[ "$JOBS" -lt 1 ]]; then
    echo "[!] JOBS 必须是 >= 1 的整数（当前：$JOBS）" >&2
    exit 1
fi

read_workspace_version() {
    local cargo_toml="$1"
    if [[ ! -f "$cargo_toml" ]]; then
        echo "[!] 找不到 Cargo.toml：$cargo_toml" >&2
        exit 1
    fi
    local ver
    ver="$(awk '
        /^[[:space:]]*\[.*\][[:space:]]*$/ {
            in_ws_pkg = ($0 ~ /^[[:space:]]*\[workspace\.package\][[:space:]]*$/)
            next
        }
        in_ws_pkg && /^[[:space:]]*version[[:space:]]*=/ {
            line = $0
            sub(/^[^"]*"/, "", line)
            sub(/".*$/, "", line)
            print line
            exit
        }
    ' "$cargo_toml")"
    if [[ -z "$ver" ]]; then
        echo "[!] 未能在 $cargo_toml 的 [workspace.package] 中找到 version" >&2
        exit 1
    fi
    printf '%s' "$ver"
}

is_forbidden_entries_in_dir() {
    local dir="$1"
    local bad=""

    # 禁止任何 .env / *.env / .env.* 文件
    bad="$(find "$dir" -type f \( -name '.env' -o -name '*.env' -o -name '.env.*' \) -print)"
    if [[ -n "$bad" ]]; then
        echo "[!] 自检失败：发现禁止打包的凭据文件：" >&2
        echo "$bad" >&2
        return 1
    fi

    # 禁止任何 *.log 文件
    bad="$(find "$dir" -type f -name '*.log' -print)"
    if [[ -n "$bad" ]]; then
        echo "[!] 自检失败：发现禁止打包的日志文件：" >&2
        echo "$bad" >&2
        return 1
    fi

    # 禁止任何 cache / watch_later / logs 目录
    bad="$(find "$dir" -type d \( -name 'cache' -o -name 'watch_later' -o -name 'logs' \) -print)"
    if [[ -n "$bad" ]]; then
        echo "[!] 自检失败：发现禁止打包的运行时目录：" >&2
        echo "$bad" >&2
        return 1
    fi

    return 0
}

verify_stage_dir() {
    local stage_dir="$1"

    local required_files=(
        "BiliYTPlayer"
        "biliyt-cli"
        "bili-ipc.lua"
        "install.sh"
        "config/mpv-common.conf"
        "config/mpv-windows.conf"
        "config/mpv-linux.conf"
        "config/input.conf"
        "config/scripts/bili-ipc.lua"
        "config/scripts/click-handler.lua"
        "biliyt_launcher.user.js"
        "README.md"
        "MIGRATION.md"
    )

    for rel in "${required_files[@]}"; do
        if [[ ! -s "$stage_dir/$rel" ]]; then
            echo "[!] 自检失败：必需文件缺失或为空：$rel" >&2
            return 1
        fi
    done

    for exe in "BiliYTPlayer" "biliyt-cli" "install.sh"; do
        if [[ ! -x "$stage_dir/$exe" ]]; then
            echo "[!] 自检失败：缺少可执行权限：$exe" >&2
            return 1
        fi
    done

    if ! cmp -s -- "$stage_dir/bili-ipc.lua" "$stage_dir/config/scripts/bili-ipc.lua"; then
        echo "[!] 自检失败：exe 同级 bili-ipc.lua 与 config/scripts/bili-ipc.lua 内容不一致" >&2
        return 1
    fi

    is_forbidden_entries_in_dir "$stage_dir"
    echo "[OK] 暂存目录自检通过：$stage_dir"
}

verify_tarball() {
    local tarball="$1"
    local pkg_name="$2"

    if [[ ! -s "$tarball" ]]; then
        echo "[!] tar 自检失败：压缩包不存在或为空：$tarball" >&2
        return 1
    fi

    local list
    list="$(tar -tzf "$tarball")"

    local required_entries=(
        "$pkg_name/BiliYTPlayer"
        "$pkg_name/biliyt-cli"
        "$pkg_name/bili-ipc.lua"
        "$pkg_name/install.sh"
        "$pkg_name/config/mpv-common.conf"
        "$pkg_name/config/mpv-windows.conf"
        "$pkg_name/config/mpv-linux.conf"
        "$pkg_name/config/input.conf"
        "$pkg_name/config/scripts/bili-ipc.lua"
        "$pkg_name/config/scripts/click-handler.lua"
        "$pkg_name/biliyt_launcher.user.js"
        "$pkg_name/README.md"
        "$pkg_name/MIGRATION.md"
    )

    for req in "${required_entries[@]}"; do
        if ! grep -Fxq -- "$req" <<<"$list"; then
            echo "[!] tar 自检失败：压缩包缺少条目：$req" >&2
            return 1
        fi
    done

    # 条目级黑名单检查
    local bad_entry=""
    while IFS= read -r entry; do
        [[ -z "$entry" ]] && continue
        local trimmed="${entry%/}"
        local base="${trimmed##*/}"
        if [[ "$base" == ".env" || "$base" == *.env || "$base" == .env.* ]]; then
            bad_entry="$entry"
            break
        fi
        if [[ "$base" == *.log ]]; then
            bad_entry="$entry"
            break
        fi
        case "/$trimmed/" in
            */cache/*|*/watch_later/*|*/logs/*)
                bad_entry="$entry"
                break
                ;;
        esac
    done <<<"$list"

    if [[ -n "$bad_entry" ]]; then
        echo "[!] tar 自检失败：压缩包包含禁止条目：$bad_entry" >&2
        return 1
    fi

    # 额外解压到临时目录做一次完整性与可执行性复核
    local tmp_verify
    tmp_verify="$(mktemp -d "${TMPDIR:-/tmp}/biliyt-tar-verify.XXXXXX")"
    trap 'rm -rf -- "$tmp_verify"' RETURN
    tar -C "$tmp_verify" -xzf "$tarball"
    verify_stage_dir "$tmp_verify/$pkg_name" >/dev/null
    rm -rf -- "$tmp_verify"
    trap - RETURN

    echo "[OK] tar.gz 条目与解压复核通过：$tarball"
}

VERSION="$(read_workspace_version "$RUST_DIR/Cargo.toml")"
PKG_NAME="BiliYTPlayer-v${VERSION}-linux-x86_64"
STAGE_DIR="$OUT_DIR/$PKG_NAME"
TARBALL="$OUT_DIR/${PKG_NAME}.tar.gz"

echo "[*] 打包 $PKG_NAME"
echo "[*] 仓库根   : $REPO_ROOT"
echo "[*] Rust 目录: $RUST_DIR"
echo "[*] 输出目录 : $OUT_DIR"

if [[ "$SKIP_BUILD" != "1" ]]; then
    echo "[*] 构建 release 二进制（JOBS=$JOBS, CARGO_OFFLINE=$CARGO_OFFLINE）..."
    cargo_args=(build --release --locked -p biliyt-app -p biliyt-cli -j "$JOBS")
    if [[ "$CARGO_OFFLINE" == "1" ]]; then
        cargo_args+=(--offline)
    fi
    (cd -- "$RUST_DIR" && cargo "${cargo_args[@]}")
else
    echo "[*] 跳过 cargo build（SKIP_BUILD=1）"
fi

APP_BIN="$RUST_DIR/target/release/biliyt-app"
CLI_BIN="$RUST_DIR/target/release/biliyt-cli"
CONFIG_SRC="$RUST_DIR/config"
LUA_SRC="$CONFIG_SRC/scripts/bili-ipc.lua"
INSTALL_SRC="$SCRIPT_DIR/install.sh"
USERJS_SRC="$REPO_ROOT/extras/biliyt-link/biliyt_launcher.user.js"
README_SRC="$RUST_DIR/README.md"
MIGRATION_SRC="$RUST_DIR/MIGRATION.md"

for f in "$APP_BIN" "$CLI_BIN" "$LUA_SRC" "$INSTALL_SRC" "$USERJS_SRC" "$README_SRC" "$MIGRATION_SRC"; do
    if [[ ! -f "$f" ]]; then
        echo "[!] 缺少必需源文件：$f" >&2
        exit 1
    fi
done

mkdir -p -- "$OUT_DIR"
rm -rf -- "$STAGE_DIR" "$TARBALL"
mkdir -p -- "$STAGE_DIR"

echo "[*] 组装暂存目录..."
cp -a -- "$APP_BIN" "$STAGE_DIR/BiliYTPlayer"
cp -a -- "$CLI_BIN" "$STAGE_DIR/biliyt-cli"
cp -a -- "$LUA_SRC" "$STAGE_DIR/bili-ipc.lua"
cp -a -- "$INSTALL_SRC" "$STAGE_DIR/install.sh"
cp -a -- "$USERJS_SRC" "$STAGE_DIR/biliyt_launcher.user.js"
cp -a -- "$README_SRC" "$STAGE_DIR/README.md"
cp -a -- "$MIGRATION_SRC" "$STAGE_DIR/MIGRATION.md"
cp -a -- "$CONFIG_SRC" "$STAGE_DIR/config"

# 防止源配置目录误混入运行时脏文件
find "$STAGE_DIR/config" -type f \( -name '.env' -o -name '*.env' -o -name '.env.*' -o -name '*.log' \) -delete
find "$STAGE_DIR/config" -type d \( -name 'cache' -o -name 'watch_later' -o -name 'logs' \) -exec rm -rf -- {} +

chmod 755 -- "$STAGE_DIR/BiliYTPlayer" "$STAGE_DIR/biliyt-cli" "$STAGE_DIR/install.sh"

verify_stage_dir "$STAGE_DIR"

echo "[*] 打包 tar.gz：$TARBALL"
tar -C "$OUT_DIR" -czf "$TARBALL" "$PKG_NAME"

verify_tarball "$TARBALL" "$PKG_NAME"

BYTES="$(wc -c < "$TARBALL" | tr -d ' ')"
HUMAN="$(du -h -- "$TARBALL" | awk '{print $1}')"
SHA="$(sha256sum -- "$TARBALL" | awk '{print $1}')"

echo ""
echo "=== Linux Package Ready ==="
echo "Archive : $TARBALL"
echo "Size    : $BYTES bytes ($HUMAN)"
echo "SHA256  : $SHA"
