#!/bin/bash
# Значки оружия для колеса и карточки (src/weapon_wheel.rs): белые силуэты 24×24 → PNG 96×96.
# Цвет оружия даёт игра (ImageNode::color). Нужен rsvg-convert (librsvg).
set -euo pipefail
OUT=$(dirname "$0")/../assets/ui/weapons
mkdir -p "$OUT"
# Без ассоциативных массивов: /bin/bash на macOS — 3.2, в нём нет declare -A.
icon() {
  echo "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" fill=\"#fff\">$2</svg>" \
    | rsvg-convert -w 96 -h 96 -o "$OUT/$1.png"
}
icon mg '<path d="M2 10.5h11v3H2zM12 9h5v6h-5zM17 10h4v1.5h-4zM17 12.5h4V14h-4zM13 15h2.5v4H13z"/>'
icon mortar '<path d="M3 19h13v2.5H3zM6.2 18.2 15.6 4.8l3.3 2.3-9.4 13.4zM15 3.4l4.9 3.4-.9 1.2-4.9-3.4z"/>'
icon rockets '<path d="M20.5 3.5c-4 .2-7.4 2-9.6 5.2L7.8 13l3.2 3.2 4.3-3.1c3.2-2.2 5-5.6 5.2-9.6zM7 14.2l2.8 2.8-3.6 3.6-1.4-.2-.2-1.4zM6.2 11.3l2.3-2.6-3.7.3-2 2.3zM12.7 15.5l-2.6 2.3-.3 3.7 2.3-2z"/>'
icon homing '<path d="M9.5 3.5c-2.8.3-5 1.6-6.3 3.8l-1 1.8 2.2 2.2 1.8-1c2.2-1.3 3.5-3.5 3.8-6.3z"/><circle cx="17" cy="17" r="4.6" fill="none" stroke="#fff" stroke-width="1.8"/><circle cx="17" cy="17" r="1.5"/><path d="M6.5 12.5c1.5 3 4 4.6 6.3 4.8" fill="none" stroke="#fff" stroke-width="1.6" stroke-dasharray="1.6 1.6"/>'
icon laser '<path d="M3 9.5 7.5 5 12 9.5 7.5 14z"/><path d="M10.5 11.3h11v1.9h-11z"/><path opacity=".55" d="M10.5 9.6h11v1h-11zM10.5 13.9h11v1h-11z"/>'
icon airstrike '<path d="M12 2.5c.9 0 1.4 1 1.4 2.4v4.3l7.6 4.4v2l-7.6-2.2v4.3l2.4 1.8v1.6L12 20.2l-3.8.9v-1.6l2.4-1.8v-4.3L3 15.6v-2l7.6-4.4V4.9c0-1.4.5-2.4 1.4-2.4z"/>'
