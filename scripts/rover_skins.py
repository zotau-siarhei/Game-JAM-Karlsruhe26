# Скины луноходов напарников: перекраска бирюзовых деталей базовой текстуры ровера (корпус и гусеницы)
# в красный, зелёный и жёлтый; белое, серое и тёмно-синее остаётся. Модель не меняется — игра кладёт
# текстуру `assets/models/skins/<модель>_<цвет>.png` поверх той же сетки, как скины жителей.
#
#   uv run --with pillow --with numpy python3 -I scripts/rover_skins.py <папка-результата>
#
# В папку пишутся скины и превью (`preview_*.png`: исходник и три цвета рядом). В `assets/models/skins`
# они попадают после одобрения (правило 3D-моделей в CLAUDE.md).
import io
import json
import struct
import sys
from pathlib import Path

import numpy as np
from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
MODELS = ["rover_body", "rover_track"]
# Цвет -> оттенок (градусы HSV) и множители насыщенности и яркости: жёлтому нужна яркость, иначе он
# выходит горчичным, красному — чуть темнее, чтобы не был розовым.
TARGETS = {
    "red": (356.0, 1.05, 0.92),
    "green": (122.0, 1.0, 0.95),
    "yellow": (48.0, 1.1, 1.18),
}
# Бирюза ровера (#0ba2a2, #0da3a2, #10bab3, #1cc3bd) — оттенок около 178°.
TEAL_HUE = 178.0
HUE_WIDTH = 22.0
MIN_SATURATION = 0.28


def base_texture(model: str) -> Image.Image:
    """Базовая текстура (baseColorTexture) из GLB."""
    data = (ROOT / "assets/models" / f"{model}.glb").read_bytes()
    json_length = struct.unpack_from("<I", data, 12)[0]
    doc = json.loads(data[20 : 20 + json_length])
    binary = data[20 + json_length + 8 :]
    texture = doc["textures"][doc["materials"][0]["pbrMetallicRoughness"]["baseColorTexture"]["index"]]
    view = doc["bufferViews"][doc["images"][texture["source"]]["bufferView"]]
    start = view.get("byteOffset", 0)
    return Image.open(io.BytesIO(binary[start : start + view["byteLength"]])).convert("RGBA")


def rgb_to_hsv(rgb: np.ndarray) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    r, g, b = rgb[..., 0], rgb[..., 1], rgb[..., 2]
    high = rgb.max(axis=-1)
    low = rgb.min(axis=-1)
    delta = high - low
    hue = np.zeros_like(high)
    nonzero = delta > 1e-6
    rr = nonzero & (high == r)
    gg = nonzero & (high == g) & ~rr
    bb = nonzero & ~rr & ~gg
    hue[rr] = ((g - b)[rr] / delta[rr]) % 6.0
    hue[gg] = (b - r)[gg] / delta[gg] + 2.0
    hue[bb] = (r - g)[bb] / delta[bb] + 4.0
    hue *= 60.0
    saturation = np.where(high > 1e-6, delta / np.maximum(high, 1e-6), 0.0)
    return hue, saturation, high


def hsv_to_rgb(hue: np.ndarray, saturation: np.ndarray, value: np.ndarray) -> np.ndarray:
    h = (hue % 360.0) / 60.0
    c = value * saturation
    x = c * (1.0 - np.abs(h % 2.0 - 1.0))
    m = value - c
    zero = np.zeros_like(h)
    sector = np.floor(h).astype(int) % 6
    # Каналы каждого сектора — по маске в один выходной массив: шесть полных RGB-копий
    # текстуры 2048×2048 заняли бы больше полугигабайта.
    choices = [(c, x, zero), (x, c, zero), (zero, c, x), (zero, x, c), (x, zero, c), (c, zero, x)]
    rgb = np.zeros(h.shape + (3,))
    for index, channels in enumerate(choices):
        mask = sector == index
        for channel, source in enumerate(channels):
            rgb[mask, channel] = source[mask]
    return rgb + m[..., None]


def recolor(image: Image.Image, target: tuple[float, float, float]) -> Image.Image:
    """Бирюзу — в целевой оттенок; переход по краю зоны мягкий, чтобы не было ореолов."""
    pixels = np.asarray(image).astype(np.float64) / 255.0
    rgb, alpha = pixels[..., :3], pixels[..., 3:]
    hue, saturation, value = rgb_to_hsv(rgb)
    distance = np.abs((hue - TEAL_HUE + 180.0) % 360.0 - 180.0)
    weight = np.clip((HUE_WIDTH - distance) / 8.0, 0.0, 1.0) * np.clip((saturation - MIN_SATURATION) / 0.12, 0.0, 1.0)
    new_hue, saturation_scale, value_scale = target
    shifted = hsv_to_rgb(
        np.full_like(hue, new_hue),
        np.clip(saturation * saturation_scale, 0.0, 1.0),
        np.clip(value * value_scale, 0.0, 1.0),
    )
    result = rgb * (1.0 - weight[..., None]) + shifted * weight[..., None]
    out = np.concatenate([result, alpha], axis=-1)
    return Image.fromarray(np.round(out * 255.0).astype(np.uint8), "RGBA")


def main() -> None:
    out = Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)
    for model in MODELS:
        source = base_texture(model)
        print(model, source.size, "доля бирюзы:", end=" ")
        variants = [source]
        for color, target in TARGETS.items():
            skin = recolor(source, target)
            skin.convert("RGB").save(out / f"{model}_{color}.png", optimize=True)
            variants.append(skin)
        changed = np.mean(np.any(np.asarray(variants[1])[..., :3] != np.asarray(source)[..., :3], axis=-1))
        print(f"{changed:.1%}")
        # Превью: исходник и три цвета в ряд, уменьшенные.
        thumb = 512
        sheet = Image.new("RGB", (thumb * len(variants), thumb), "white")
        for index, image in enumerate(variants):
            sheet.paste(image.convert("RGB").resize((thumb, thumb)), (thumb * index, 0))
        sheet.save(out / f"preview_{model}.png")


if __name__ == "__main__":
    main()
