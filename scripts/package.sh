#!/usr/bin/env bash
# 打一个便携包：dist/ 里放的就是「屏幕保护程序」需要的全部文件。
#
#   bash scripts/package.sh
#
# 产物：
#   dist/test-wallpaper.scr   ← 双击/右键安装用这个
#   dist/mpv.exe              ← 播放器，必须和 .scr 同目录
#   dist/d3dcompiler_43.dll   ← mpv 的依赖
set -euo pipefail
cd "$(dirname "$0")/.."

CARGO="${CARGO:-cargo}"

echo "==> 编译（release）"
"$CARGO" build --release

DIST=dist
rm -rf "$DIST"
mkdir -p "$DIST"

echo "==> 组装"
# .scr 就是改了扩展名的 exe：同一个程序，系统带 /s 参数调起来就是屏保。
cp target/release/test-wallpaper.exe "$DIST/test-wallpaper.scr"
cp vendor/mpv/mpv.exe "$DIST/"
for dll in vendor/mpv/*.dll; do
    [ -e "$dll" ] && cp "$dll" "$DIST/"
done

echo "==> 完成：$(pwd)/$DIST"
ls -lh "$DIST"
echo
echo "装成屏保（二选一）："
echo "  1) 在 dist 目录里跑：test-wallpaper.scr scr-install"
echo "     等待时间与「恢复时显示登录屏幕」请在 Windows 屏保设置里改："
echo "     control desk.cpl,,@screensaver"
echo "  2) 右键 dist/test-wallpaper.scr → 安装"
echo "     或者 设置 → 个性化 → 锁屏界面 → 屏幕保护程序 → 浏览到它"
