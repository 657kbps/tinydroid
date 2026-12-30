#!/bin/bash
# one.sh [linux] [web] [wine]: multiple devices may run on the same computer (with separate --data folders and ports).
# Verifies that two Linux instances run concurrently, that --program rejects non-device callers, and that two browser tabs start independently.
# From outside: BIN or P, SYS, O (logs)
cd "$(dirname "$0")/.."; [ -n "$P" ] && BIN=${BIN:-$PWD/target/$P/tinydroid}; . tools/dev/env.sh; B=$(realpath "$BIN"); SYS=$(realpath "$SYS"); T=$(mktemp -d); O=$(realpath -m "${O:-target/one}"); N=0; F=0
trap 'pkill -9 -f "$T/"; rm -rf "$T"' EXIT; mkdir -p "$O"; rm -f "$O"/*.log
ok() { if eval "$2"; then N=$((N + 1)); else F=$((F + 1)); echo "FAILED: $1${3:+: $(tail -3 "$3" 2> /dev/null | tr '\r\n' '  ' | cut -c1-300)}"; fi; }
now() { echo $(($(date +%s%N) / 1000000)); }
till() { local e=$(($(now) + $1 * 1000)); shift; until eval "$1"; do [ $(now) -gt $e ] && return 1; sleep .05; done; }

t_linux() {
  dev() { local d=$1; shift; "$B" --sys $SYS --data $T/$d --no-adb --serve 0 "$@" > $O/$d.log 2>&1 & }
  up() { till ${2:-10} "grep -qs localhost $O/$1.log"; }
  dev a; local a=$!
  dev b; local b=$!
  ok "first device starts" "up a" $O/a.log
  ok "second device starts concurrently" "up b" $O/b.log
  ok "both stay alive together" "kill -0 $a && kill -0 $b"
  "$B" --program < /dev/null > $O/program.log 2>&1
  ok "nobody else starts a program of an app" "[ $? = 3 ]" $O/program.log
  kill -9 $a $b 2> /dev/null; wait $a $b 2> /dev/null
}

t_web() {
  local c=${TINYDROID_BROWSER:-$(command -v google-chrome-stable google-chrome chromium chromium-browser microsoft-edge brave-browser | head -1)}; [ -n "$c" ] || { echo "no browser here: two tabs are not tried"; return; }
  ok "two tabs start independently" "timeout 40 python3 - '$c' $T > $O/web.log 2>&1" $O/web.log <<'END'
import http.server, socketserver, subprocess, sys, threading
c, t = sys.argv[1:]; seen, end = [], threading.Event()
PAGE = '''<!doctype html><script>
const wait = ms => new Promise(r => setTimeout(r, ms)), tab = u => { const f = document.createElement('iframe'); f.src = u; document.body.append(f); return f; };
onload = async () => {
  tab('index.html'); await wait(500);
  tab('index.html'); await wait(5000); await fetch('end');
};
</script><body>'''
class H(http.server.SimpleHTTPRequestHandler):
    def __init__(s, *a): super().__init__(*a, directory='web/www')
    def do_GET(s):
        p = s.path.split('?')[0][1:]
        if p in ('x.pack', 'end'): seen.append(p)
        if p == 'end' or seen.count('x.pack') >= 2: end.set()
        b = {'': PAGE, 'packs.json': '{"apps": {}, "packs": [{"file": "x.pack", "size": 1}]}', 'end': ''}.get(p)
        if b is None: return super().do_GET() if p in ('index.html', 'device.js') else s.send_error(404)
        s.send_response(200); s.send_header('Content-Type', 'text/html' if p == '' else 'application/json'); s.send_header('Content-Length', str(len(b))); s.end_headers(); s.wfile.write(b.encode())
    def log_message(s, *a): pass
class S(socketserver.ThreadingMixIn, http.server.HTTPServer): daemon_threads = True
w = S(('127.0.0.1', 0), H); threading.Thread(target=w.serve_forever, daemon=True).start()
p = subprocess.Popen([c, '--headless=new', '--no-sandbox', '--disable-gpu', '--no-first-run', f'--user-data-dir={t}/chrome', f'http://127.0.0.1:{w.server_port}/'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
end.wait(35); p.kill(); p.wait(); print(seen); sys.exit(0 if seen.count('x.pack') >= 2 else 1)
END
}

t_wine() {
  echo "wine multi-instance check not automated"
}

if [ $# = 0 ]; then
  for n in linux web; do O=$O/$n bash tests/one.sh $n > $T/$n.out 2>&1 & done; wait; grep -hv '^one: ' $T/*.out
  read N F <<< "$(awk '/^one: / { n += $2; f += $4; k++ } END { print n + 0, f + 2 - k }' $T/*.out)"
else for n in "$@"; do t_$n; done; fi
echo "one: $N ok, $F failed"; [ $F = 0 ]
