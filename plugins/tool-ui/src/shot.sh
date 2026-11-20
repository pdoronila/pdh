# ui.screenshot: build the workspace's pdh-gui, open it in preview mode on
# the running daemon, capture its window, print it as base64 JPEG.
# Arguments: <checkout> <width>x<height> <wait seconds> [session id]
set -u
checkout=$1 size=$2 wait=$3 session=${4:-}
cd "$checkout" || exit 2
[ -f Cargo.toml ] && [ -d clients/gui ] || { echo "$checkout is not a PDH checkout (no clients/gui)" >&2; exit 2; }
dir=$(mktemp -d)
pid=
trap '[ -n "$pid" ] && kill "$pid" 2>/dev/null; rm -rf "$dir"' EXIT
bin=$(cargo build -q -p pdh-gui --bin pdh-gui --message-format=json-render-diagnostics 2>"$dir/build.err" |
  sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -1)
if [ -z "$bin" ] || [ ! -x "$bin" ]; then
  echo "pdh-gui did not build:" >&2; tail -40 "$dir/build.err" >&2; exit 3
fi
if [ -n "$session" ]; then
  "$bin" --preview --size "$size" --session "$session" >"$dir/gui.log" 2>&1 &
else
  "$bin" --preview --size "$size" >"$dir/gui.log" 2>&1 &
fi
pid=$!
sleep "$wait"
if ! kill -0 "$pid" 2>/dev/null; then
  echo "pdh-gui exited before the capture:" >&2; tail -20 "$dir/gui.log" >&2; pid=; exit 4
fi
id=$(osascript -l JavaScript - "$pid" <<'JS'
ObjC.import('CoreGraphics');
function run(argv) {
  var list = ObjC.castRefToObject($.CGWindowListCopyWindowInfo($.kCGWindowListOptionOnScreenOnly, $.kCGNullWindowID));
  for (var i = 0; i < list.count; i++) {
    var w = list.objectAtIndex(i);
    if (w.objectForKey('kCGWindowOwnerPID').js == parseInt(argv[0]) && w.objectForKey('kCGWindowLayer').js == 0)
      return String(w.objectForKey('kCGWindowNumber').js);
  }
  return '';
}
JS
)
if [ -z "$id" ]; then
  echo "pdh-gui has no window on screen (is the screen locked?)" >&2; tail -20 "$dir/gui.log" >&2; exit 4
fi
if ! screencapture -x -o -l"$id" "$dir/shot.png" 2>"$dir/cap.err" || [ ! -s "$dir/shot.png" ]; then
  echo "screencapture failed; give the app that started the PDH daemon Screen Recording permission (System Settings > Privacy & Security):" >&2
  cat "$dir/cap.err" >&2; exit 5
fi
sips -Z 1568 -s format jpeg -s formatOptions 80 "$dir/shot.png" --out "$dir/shot.jpg" >/dev/null 2>&1 || exit 6
base64 -i "$dir/shot.jpg"
