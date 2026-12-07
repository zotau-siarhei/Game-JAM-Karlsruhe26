#!/usr/bin/env bash
# Сборка под macOS для раздачи: приложение .app с ассетами и иконкой и zip для передачи.
# Результат — target/macos/SpaceGuard.app и target/macos/SpaceGuard-macos-<версия>.zip.
#
#   scripts/build-macos.sh                  # универсальная: arm64 (Apple Silicon) и x86_64 (Intel) в одном файле
#   scripts/build-macos.sh --arch=arm64     # только Apple Silicon (aarch64-apple-darwin)
#   scripts/build-macos.sh --arch=x86_64    # только Intel (x86_64-apple-darwin)
#   scripts/build-macos.sh --fast           # профиль fast (без LTO): собирается в разы быстрее, для проверки
#   scripts/build-macos.sh --run            # собрать и открыть приложение
#
# Один раз поставить: Xcode Command Line Tools и rustup target add aarch64-apple-darwin x86_64-apple-darwin.
# Первая универсальная сборка release — 30–60 минут (обе архитектуры с нуля, LTO), дальше зависимости в кэше.
#
# Вход Google вшивается при сборке: переменные SPACE_GUARD_GOOGLE_CLIENT_ID/SECRET, без них — google-auth.txt
# этого worktree или основной копии (сам файл в приложение не попадает). Сервер — константы VPS из
# src/net/server.rs; SPACE_GUARD_BUILD_* из окружения сборки не берутся, чтобы не вшить отладочный сервер.
#
# Подпись — ad-hoc, без нотаризации: на другом Mac первый запуск — «Системные настройки → Конфиденциальность
# и безопасность → Всё равно открыть» или `xattr -dr com.apple.quarantine SpaceGuard.app`.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd "$root"

bundle_id=io.github.zotausiarhei.spaceguard
min_macos=11.0
arch=universal
profile=release
run=0
for arg in "$@"; do
    case "$arg" in
        --arch=arm64|--arch=aarch64) arch=arm64 ;;
        --arch=x86_64|--arch=intel) arch=x86_64 ;;
        --arch=universal) arch=universal ;;
        --fast) profile=fast ;;
        --run) run=1 ;;
        *) echo "неизвестный ключ: $arg" >&2; exit 1 ;;
    esac
done

case "$arch" in
    arm64) targets=(aarch64-apple-darwin) ;;
    x86_64) targets=(x86_64-apple-darwin) ;;
    universal) targets=(aarch64-apple-darwin x86_64-apple-darwin) ;;
esac
installed=$(rustup target list --installed)
for target in "${targets[@]}"; do
    if ! grep -qx "$target" <<<"$installed"; then
        echo "нет таргета $target: rustup target add $target" >&2
        exit 1
    fi
done

# Клиент Google: окружение, иначе google-auth.txt.
if [[ -z "${SPACE_GUARD_GOOGLE_CLIENT_ID:-}" ]]; then
    main_copy=$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")
    for file in "$root/google-auth.txt" "$main_copy/google-auth.txt"; do
        if [[ -f "$file" ]]; then
            set -a
            # shellcheck disable=SC1090
            source "$file" >/dev/null 2>&1
            set +a
            break
        fi
    done
fi
if [[ -z "${SPACE_GUARD_GOOGLE_CLIENT_ID:-}" ]]; then
    echo "внимание: клиента Google нет — в мультиплеере будет «не настроено»" >&2
fi
unset SPACE_GUARD_BUILD_SERVER SPACE_GUARD_BUILD_RELAY SPACE_GUARD_BUILD_RELAY_ROOT
export MACOSX_DEPLOYMENT_TARGET=$min_macos

binaries=()
for target in "${targets[@]}"; do
    echo "== $target, профиль $profile"
    # Инкрементальные файлы при сборке для раздачи не нужны: только место на диске.
    CARGO_INCREMENTAL=0 cargo build --profile "$profile" --target "$target"
    binaries+=("target/$target/$profile/space_guard")
done

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
out=target/macos
app=$out/SpaceGuard.app
zip=$out/SpaceGuard-macos-$version.zip
rm -rf "$app" "$zip"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

exe=$app/Contents/MacOS/space_guard
if ((${#binaries[@]} > 1)); then
    lipo -create -output "$exe" "${binaries[@]}"
else
    cp "${binaries[0]}" "$exe"
fi
# Без отладочных символов: файл в разы меньше (rust-objcopy в toolchain может не уметь, strip Xcode умеет).
strip -S "$exe"
lipo -info "$exe"

# Ассеты рядом с исполняемым файлом: загрузчик Bevy ищет `assets` в папке программы.
# Без черновиков озвучки и служебных файлов: шрифт и профили платформ вшиты в программу.
rsync -a --exclude '.DS_Store' --exclude '*.md' --exclude 'voice/raw' --exclude 'voice/preview.html' \
    --exclude 'voice/voices.json' --exclude 'platform' --exclude 'fonts/DejaVuSansMono.ttf' assets "$app/Contents/MacOS/"

# Иконка — из того же исходника, что у Android (android/icon/source.png).
iconset=$out/AppIcon.iconset
rm -rf "$iconset"
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" android/icon/source.png --out "$iconset/icon_${size}x${size}.png" >/dev/null
    sips -z $((size * 2)) $((size * 2)) android/icon/source.png --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/AppIcon.icns"
rm -rf "$iconset"

cat >"$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key><string>Space Guard</string>
	<key>CFBundleDisplayName</key><string>Space Guard</string>
	<key>CFBundleExecutable</key><string>space_guard</string>
	<key>CFBundleIdentifier</key><string>$bundle_id</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleShortVersionString</key><string>$version</string>
	<key>CFBundleVersion</key><string>$(git rev-list --count HEAD)</string>
	<key>CFBundleIconFile</key><string>AppIcon</string>
	<key>LSMinimumSystemVersion</key><string>$min_macos</string>
	<key>LSApplicationCategoryType</key><string>public.app-category.action-games</string>
	<key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

# Подпись ad-hoc: без подписи arm64 не запускается вовсе. Нотаризации нет (нужен Developer ID).
codesign --force --deep --sign - "$app"
codesign --verify --deep --strict "$app"

(cd "$out" && ditto -c -k --keepParent SpaceGuard.app "$(basename "$zip")")
du -sh "$app" "$zip"
echo "готово: $root/$zip"

if ((run)); then
    open "$app"
fi
