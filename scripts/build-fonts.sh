#!/usr/bin/env bash
# build-fonts.sh — rebuild the fonts in crates/lyra-app/assets/fonts from Google Fonts.
#
# Each one keeps its whole weight range, so the lyrics weight setting works, and only the
# Latin, Greek and Cyrillic letters. Other scripts use the system's fonts. They get names of
# their own so that an installed copy with fewer weights is never used instead.
# The licences are in THIRD_PARTY_NOTICES.md. Needs curl and uv.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
out="$root/crates/lyra-app/assets/fonts"
commit=${GOOGLE_FONTS_COMMIT:-ba5b6e57f9ba58c967fbe54dafb5eaa12fcc77c9}
base="https://raw.githubusercontent.com/google/fonts/$commit/ofl"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$out"

build() { # preset, folder, file, axis to pin (optional)
    curl -fsSL -g "$base/$2/$3" -o "$work/$1.ttf"
    uv run -q --no-project --with fonttools==4.60.1 python - "$work/$1.ttf" "$out/$1.ttf" "Lyra $1" ${4:+"$4"} <<'PY'
import sys
from fontTools import subset
from fontTools.ttLib import TTFont
from fontTools.varLib import instancer

src, dst, family, *pin = sys.argv[1:]
font = TTFont(src)
options = subset.Options(hinting=False, notdef_outline=True, name_IDs=["*"])
options.drop_tables += ["DSIG", "MVAR"]
cut = subset.Subsetter(options)
ranges = [(0x20, 0x24F), (0x259, 0x259), (0x2B0, 0x36F), (0x370, 0x3FF), (0x400, 0x52F),
          (0x1E00, 0x1EFF), (0x2000, 0x206F), (0x20A0, 0x20BF), (0x2122, 0x2122)]
cut.populate(unicodes=[c for a, b in ranges for c in range(a, b + 1)])
cut.subset(font)
if pin:
    axis, value = pin[0].split("=")
    font = instancer.instantiateVariableFont(font, {axis: float(value)})
names = font["name"]
for record in list(names.names):
    if record.nameID in (0, 13, 14):  # copyright and licence stay as they are
        continue
    names.removeNames(record.nameID, record.platformID, record.platEncID, record.langID)
for name_id, value in {1: family, 2: "Regular", 3: family, 4: family, 6: family.replace(" ", "")}.items():
    names.setName(value, name_id, 3, 1, 0x409)
for instance in font["fvar"].instances:
    instance.subfamilyNameID, instance.postscriptNameID = 2, 0xFFFF
font["fvar"].axes[0].axisNameID = 2
if "STAT" in font:
    del font["STAT"]
font.save(dst)
PY
}

build Sans inter 'Inter[opsz,wght].ttf' opsz=32
build Serif sourceserif4 'SourceSerif4[opsz,wght].ttf' opsz=32
build Poetic playfairdisplay 'PlayfairDisplay-Italic[wght].ttf'
build Editorial cormorantgaramond 'CormorantGaramond[wght].ttf'
build Display outfit 'Outfit[wght].ttf'
build Script caveat 'Caveat[wght].ttf'
build Rounded nunito 'Nunito[wght].ttf'
build Mono jetbrainsmono 'JetBrainsMono[wght].ttf'
ls -l "$out"
