# view_image's VM side, run as `bash -s` with `f` (the image path) set before it.
# Over 5 MB or not PNG/JPEG/WebP (by magic bytes) is refused; over 1024x1024 or 1 MB is
# downsized with ImageMagick `convert`, or refused with how to shrink it when `convert` is absent.
# Output: one marker line ("@@view_image OK type w h b64len note" or "@@view_image ERR message"),
# then the base64 on the next line. tools/view_image.tsx parses and checks it.
lim=5242880; soft=1048576; box=1024
fail() { echo "@@view_image ERR $*"; exit 0; }
[ -e "$f" ] || fail "no such file: $f"
[ -f "$f" ] || fail "not a regular file: $f"
[ -r "$f" ] || fail "cannot read $f (permission denied)"
tmp=$(mktemp -d) || fail "cannot make a temporary directory"
trap 'rm -rf "$tmp"' EXIT
# Open the source once, bounded by the hard limit. Inspection, shrinking and encoding
# all use this private snapshot, even if another agent removes or replaces the source.
src="$tmp/source"
head -c "$((lim + 1))" -- "$f" > "$src" 2>/dev/null || fail "cannot read $f"
n=$(stat -c %s -- "$src") || fail "cannot stat image snapshot"
[ "$n" -le "$lim" ] || fail "$f is $n bytes; view_image takes images up to 5 MB. Shrink it first (e.g. convert in.png -resize 1024x1024 out.png) and view the smaller file."
sig=$(head -c 16 -- "$src" | od -An -tx1 | tr -d ' \n')
case "$sig" in
  89504e470d0a1a0a*) t=png ;;
  ffd8ff*) t=jpeg ;;
  52494646????????57454250*) t=webp ;;
  *) fail "$f is not a PNG, JPEG or WebP image (by its first bytes)" ;;
esac
hasnode=; command -v node >/dev/null 2>&1 && hasnode=1
hasim=; command -v convert >/dev/null 2>&1 && hasim=1
hasid=; command -v identify >/dev/null 2>&1 && hasid=1
nodedims() {
  node -e '
const fs = require("fs");
const b = fs.readFileSync(process.argv[1]);
function parse(b) {
  if (b.length >= 24 && b[0] === 137 && b[1] === 80 && b[2] === 78 && b[3] === 71 &&
      b[4] === 13 && b[5] === 10 && b[6] === 26 && b[7] === 10) {
    return [b.readUInt32BE(16), b.readUInt32BE(20)];
  }
  if (b.length >= 4 && b[0] === 255 && b[1] === 216) {
    let i = 2;
    while (i + 9 < b.length) {
      if (b[i] !== 255) { i++; continue; }
      const m = b[i + 1];
      if (m === 1 || m === 216 || m === 255 || (m >= 208 && m <= 215)) {
        i += (m === 255 ? 1 : 2);
        continue;
      }
      if (m >= 192 && m <= 207 && m !== 196 && m !== 200 && m !== 204) {
        return [b.readUInt16BE(i + 7), b.readUInt16BE(i + 5)];
      }
      const seg = b.readUInt16BE(i + 2);
      if (seg < 2) break;
      i += 2 + seg;
    }
    return null;
  }
  if (b.length >= 30 && b.toString("ascii", 0, 4) === "RIFF" && b.toString("ascii", 8, 12) === "WEBP") {
    const c = b.toString("ascii", 12, 16);
    if (c === "VP8 ") {
      return [b.readUInt16LE(26) & 16383, b.readUInt16LE(28) & 16383];
    }
    if (c === "VP8L") {
      const v = b.readUInt32LE(21);
      return [(v & 16383) + 1, ((v >>> 14) & 16383) + 1];
    }
    if (c === "VP8X") {
      const w = 1 + (b[24] | (b[25] << 8) | (b[26] << 16));
      const h = 1 + (b[27] | (b[28] << 8) | (b[29] << 16));
      return [w, h];
    }
  }
  return null;
}
const d = parse(b);
console.log(d ? d[0] + " " + d[1] : "? ?");
' -- "$1"
}
dims() {
  if [ -n "$hasnode" ]; then
    d=$(nodedims "$1" 2>/dev/null || true)
    case "$d" in
      [0-9]*" "[0-9]*) echo "$d"; return ;;
    esac
  fi
  if [ -n "$hasid" ]; then identify -format '%w %h\n' "$1[0]" 2>/dev/null && return; fi
  if [ "$(head -c 8 -- "$1" | od -An -tx1 | tr -d ' \n')" = 89504e470d0a1a0a ]; then
    set -- $(od -An -tu1 -j16 -N8 -- "$1")
    echo $(( ($1 << 24) | ($2 << 16) | ($3 << 8) | $4 )) $(( ($5 << 24) | ($6 << 16) | ($7 << 8) | $8 ))
    return
  fi
  echo "? ?"
}
set -- $(dims "$src"); w=$1; h=$2
big=; [ "$n" -gt "$soft" ] && big=1
case "$w$h" in *[!0-9]*|'') ;; *) { [ "$w" -gt "$box" ] || [ "$h" -gt "$box" ]; } && big=1 ;; esac
out="$src"; note=
if [ -n "$big" ]; then
  o=
  if [ -n "$hasim" ]; then
    convert "$src[0]" -resize "$box"x"$box>" "$tmp/out.png" 2>/dev/null && o="$tmp/out.png"
    if [ -n "$o" ] && [ "$(stat -c %s -- "$o")" -gt "$soft" ]; then
      convert "$src[0]" -resize "$box"x"$box>" -quality 85 "$tmp/out.jpg" 2>/dev/null && o="$tmp/out.jpg"
    fi
  fi
  [ -n "$o" ] && [ -f "$o" ] || fail "$f is $w x $h, $n bytes: over 1024x1024 or 1 MB, and this VM has no ImageMagick convert to shrink it. Install ImageMagick (apt-get install imagemagick), or shrink it another way to at most 1024x1024, then view the smaller file."
  case "$o" in *.jpg) t=jpeg ;; *) t=png ;; esac
  note="downsized from $w"x"$h"
  out="$o"
  set -- $(dims "$o"); w=$1; h=$2
fi
b64=$(base64 -w0 -- "$out" 2>/dev/null) || fail "cannot encode image from $f"
[ -n "$b64" ] || fail "empty image from $f"
b64len=$(printf %s "$b64" | wc -c)
printf '@@view_image OK %s %s %s %s %s\n%s\n' "$t" "$w" "$h" "$b64len" "$note" "$b64"
