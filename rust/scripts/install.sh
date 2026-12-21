#!/usr/bin/env bash
set -euo pipefail

# BiliYTPlayer Linux 用户级安装 / 卸载脚本（幂等、路径带空格安全、不自动 sudo）
#
# 用法:
#   ./install.sh              # 安装到 ${XDG_DATA_HOME:-~/.local/share}/BiliYTPlayer/
#   ./install.sh --uninstall  # 卸载安装目录、符号链接、.desktop 并注销 biliyt://（绝不动 .env）

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"

DATA_HOME="${XDG_DATA_HOME:-}"
if [[ -z "$DATA_HOME" || "$DATA_HOME" != /* ]]; then
    DATA_HOME="$HOME/.local/share"
fi

INSTALL_DIR="$DATA_HOME/BiliYTPlayer"
BIN_DIR="$HOME/.local/bin"
APPS_DIR="$DATA_HOME/applications"
DESKTOP_FILE="$APPS_DIR/biliytplayer.desktop"
APP_LINK="$BIN_DIR/BiliYTPlayer"
CLI_LINK="$BIN_DIR/biliyt-cli"
INSTALLED_APP="$INSTALL_DIR/BiliYTPlayer"
INSTALLED_CLI="$INSTALL_DIR/biliyt-cli"

escape_desktop_exec_arg() {
    local raw="$1"
    local out=""
    local i ch
    for ((i = 0; i < ${#raw}; i++)); do
        ch="${raw:i:1}"
        case "$ch" in
            '\\') out+='\\\\' ;;
            '"')  out+='\\"' ;;
            '`')  out+='\\`' ;;
            '$')  out+='\\$' ;;
            '%')  out+='%%' ;;
            *)    out+="$ch" ;;
        esac
    done
    # 对齐 linux/protocol.rs: desktop 字符串值层再次转义反斜杠
    printf '%s' "${out//\\/\\\\}"
}

uninstall() {
    echo "[*] 卸载 BiliYTPlayer..."
    if [[ -x "$INSTALLED_APP" ]]; then
        if command -v xdg-mime >/dev/null 2>&1; then
            "$INSTALLED_APP" --unregister-protocol || \
                echo "[!] 警告：注销 biliyt:// 协议返回非零，继续清理文件。" >&2
        else
            echo "[*] 未检测到 xdg-mime，跳过调用 xdg-mime 注销（仍会删除 .desktop 文件）。"
        fi
    fi

    if [[ -L "$APP_LINK" || -e "$APP_LINK" ]]; then
        rm -f -- "$APP_LINK"
        echo "[+] 已移除 $APP_LINK"
    fi
    if [[ -L "$CLI_LINK" || -e "$CLI_LINK" ]]; then
        rm -f -- "$CLI_LINK"
        echo "[+] 已移除 $CLI_LINK"
    fi
    if [[ -f "$DESKTOP_FILE" || -L "$DESKTOP_FILE" ]]; then
        rm -f -- "$DESKTOP_FILE"
        echo "[+] 已移除 $DESKTOP_FILE"
    fi
    if [[ -d "$INSTALL_DIR" ]]; then
        rm -rf -- "$INSTALL_DIR"
        echo "[+] 已移除 $INSTALL_DIR"
    fi

    echo "[+] 卸载完成。登录凭据（.env）未被修改或删除。"
}

check_system_deps() {
    local missing_any=0

    if command -v mpv >/dev/null 2>&1; then
        echo "[OK] mpv: $(command -v mpv)"
    else
        echo "[!] 未检测到 mpv（播放必需）。请自行安装："
        echo "    sudo apt update && sudo apt install mpv"
        missing_any=1
    fi

    if command -v yt-dlp >/dev/null 2>&1; then
        echo "[OK] yt-dlp: $(command -v yt-dlp)"
    elif [[ -x "$HOME/.local/bin/yt-dlp" ]]; then
        echo "[OK] yt-dlp: $HOME/.local/bin/yt-dlp"
    else
        echo "[!] 未检测到 yt-dlp（YouTube 播放必需）。请自行安装："
        echo "    sudo apt update && sudo apt install yt-dlp"
        echo "    # 或下载最新官方二进制至 ~/.local/bin/yt-dlp"
        missing_any=1
    fi

    if ! command -v deno >/dev/null 2>&1 && \
       ! command -v node >/dev/null 2>&1 && \
       ! command -v bun >/dev/null 2>&1 && \
       ! command -v qjs >/dev/null 2>&1; then
        echo "[*] 提示：未检测到 JS 运行时（deno/node/bun/qjs）。如需完整的 YouTube 格式解析，可安装："
        echo "    sudo apt install nodejs"
    fi

    # 可选：mpv-mpris 让键盘媒体键 / 桌面媒体控件能控本程序拉起的 mpv。
    # 程序会自己探测并显式 --script= 加载（带 --config-dir 时 mpv 不看
    # /etc/mpv/scripts 软链），所以装上就生效；没装也不影响播放。
    local mpris_found=""
    for cand in /usr/lib/mpv-mpris/mpris.so /usr/lib64/mpv-mpris/mpris.so \
                /usr/lib64/mpv/mpris.so /usr/lib/mpv/mpris.so \
                /usr/lib/x86_64-linux-gnu/mpv-mpris/mpris.so \
                /usr/lib/x86_64-linux-gnu/mpv/mpris.so \
                /usr/local/lib/mpv-mpris/mpris.so /etc/mpv/scripts/mpris.so; do
        if [[ -f "$cand" ]]; then mpris_found="$cand"; break; fi
    done
    if [[ -n "$mpris_found" ]]; then
        echo "[OK] mpv-mpris: $mpris_found（媒体键可用）"
    else
        echo "[*] 可选：未检测到 mpv-mpris，键盘媒体键将控不了本程序拉起的 mpv（播放不受影响）。"
        echo "    想用媒体键就装：sudo apt install mpv-mpris"
    fi

    if ! command -v xdg-mime >/dev/null 2>&1; then
        echo "[*] 提示：未检测到 xdg-mime，biliyt:// 浏览器协议关联将仅写入 .desktop 文件。"
        echo "    需要协议关联时请安装：sudo apt install xdg-utils"
    fi

    if [[ "$missing_any" -ne 0 ]]; then
        echo "[*] 已继续完成安装（不会自动执行 sudo apt）。"
    fi
}

install_app() {
    for req in "BiliYTPlayer" "biliyt-cli" "bili-ipc.lua" "config/mpv-common.conf"; do
        if [[ ! -e "$SCRIPT_DIR/$req" ]]; then
            echo "[!] 安装包不完整，缺少：$SCRIPT_DIR/$req" >&2
            exit 1
        fi
    done

    echo "[*] 检查系统依赖..."
    check_system_deps

    echo "[*] 安装目录：$INSTALL_DIR"
    mkdir -p -- "$INSTALL_DIR" "$BIN_DIR" "$APPS_DIR"

    local install_real
    install_real="$(cd -- "$INSTALL_DIR" && pwd -P)"

    if [[ "$SCRIPT_DIR" == "$install_real" ]]; then
        echo "[*] 已在目标安装目录内运行，跳过重复复制文件。"
    else
        # 幂等覆盖安装目录内容，保留同级布局（BiliYTPlayer + biliyt-cli + bili-ipc.lua + config/）
        rm -rf -- "$INSTALL_DIR/config"
        cp -a -- "$SCRIPT_DIR/BiliYTPlayer" "$INSTALL_DIR/BiliYTPlayer"
        cp -a -- "$SCRIPT_DIR/biliyt-cli" "$INSTALL_DIR/biliyt-cli"
        cp -a -- "$SCRIPT_DIR/bili-ipc.lua" "$INSTALL_DIR/bili-ipc.lua"
        cp -a -- "$SCRIPT_DIR/config" "$INSTALL_DIR/config"
        cp -a -- "$SCRIPT_DIR/install.sh" "$INSTALL_DIR/install.sh"

        for opt in "biliyt_launcher.user.js" "README.md" "MIGRATION.md"; do
            if [[ -f "$SCRIPT_DIR/$opt" ]]; then
                cp -a -- "$SCRIPT_DIR/$opt" "$INSTALL_DIR/$opt"
            fi
        done
    fi

    chmod 755 -- "$INSTALLED_APP" "$INSTALLED_CLI" "$INSTALL_DIR/install.sh"

    # ~/.local/bin 放符号链接；Linux 下 /proc/self/exe 会解析到真路径，
    # 同级 config/ 与 bili-ipc.lua 发现不受影响。
    ln -sfn -- "$INSTALLED_APP" "$APP_LINK"
    ln -sfn -- "$INSTALLED_CLI" "$CLI_LINK"
    echo "[+] 已创建符号链接：$APP_LINK -> $INSTALLED_APP"
    echo "[+] 已创建符号链接：$CLI_LINK -> $INSTALLED_CLI"

    local escaped_exec
    escaped_exec="$(escape_desktop_exec_arg "$INSTALLED_APP")"
    cat > "$DESKTOP_FILE" <<EOF
[Desktop Entry]
Type=Application
Name=BiliYTPlayer
Exec="${escaped_exec}" %u
MimeType=x-scheme-handler/biliyt;
Terminal=false
Categories=AudioVideo;Player;
EOF
    echo "[+] 已写入桌面入口：$DESKTOP_FILE"

    if command -v xdg-mime >/dev/null 2>&1; then
        if "$INSTALLED_APP" --register-protocol; then
            echo "[+] 已注册 biliyt:// 协议。"
        else
            echo "[!] 警告：BiliYTPlayer --register-protocol 返回非零（可能处于无桌面/只读环境），已继续完成安装。" >&2
        fi
    else
        echo "[*] 跳过调用 --register-protocol（缺少 xdg-mime）。"
    fi

    case ":${PATH:-}:" in
        *":$BIN_DIR:"*) ;;
        *)
            echo "[*] 提示：$BIN_DIR 不在当前 PATH 中，可在 shell 配置里加入："
            echo "    export PATH=\"\$HOME/.local/bin:\$PATH\""
            ;;
    esac

    echo ""
    echo "[+] 安装完成。"
    echo "    安装目录 : $INSTALL_DIR"
    echo "    启动 GUI : BiliYTPlayer"
    echo "    命令行   : biliyt-cli check-deps"
    echo "    卸载     : \"$INSTALL_DIR/install.sh\" --uninstall"
}

case "${1:-}" in
    "")
        install_app
        ;;
    --uninstall)
        uninstall
        ;;
    -h|--help)
        sed -n '3,9p' "$0" | sed 's/^# \{0,1\}//'
        ;;
    *)
        echo "[!] 未知参数：$1（支持无参数安装、--uninstall、--help）" >&2
        exit 2
        ;;
esac
