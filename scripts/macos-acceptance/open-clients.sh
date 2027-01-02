# shellcheck shell=bash
# AI clients that stay connected while Toolport updates itself (#1580): one
# idle, one in the middle of a long call. Source after common.sh and ui.sh.

# The last version whose updater refuses to install while a client is connected.
LAST_REFUSING=2.5.1
MOCK_DIR="$HOME/mcp-servers"
SESSIONS="$EVIDENCE/sessions"
# Startup cleanup makes two passes and is done well within this many seconds.
CLEANUP_SECS=30

# client_policy <version>: what that version's updater does with connected
# clients: "stops" them (1.x), "refuses" to install, or "keeps" them running.
client_policy() {
  local oldest
  oldest="$(printf '%s\n%s\n' "$1" "$LAST_REFUSING" | sort -t. -k1,1n -k2,2n -k3,3n | head -1)"
  if [[ "$1" == 1.* ]]; then
    echo stops
  elif [[ "$oldest" == "$1" ]]; then
    echo refuses
  else
    echo keeps
  fi
}

# The new version's startup cleanup is what used to stop the old gateway under its
# clients, so nothing is checked before it is over. Needs RELAUNCHED_AT.
startup_cleanup_done() { ((SECONDS - RELAUNCHED_AT >= CLEANUP_SECS)); }
daemon_pids() { pids_of 'toolport-gateway --daemon'; }
running() { ps -p "$1" >/dev/null 2>&1; }

# session_open <session> <entry.json>: connect a client and leave it connected.
session_open() {
  mkdir -p "$SESSIONS/$1"
  node "$_UI_HERE/mcp-session.mjs" "$2" "$SESSIONS/$1" >"$SESSIONS/$1/session.log" 2>&1 &
  wait_for 60 test -s "$SESSIONS/$1/ready"
}

# session_send <session> <call> [tool] [message]: start a call without waiting
# for its answer. Without a tool it lists the tools.
session_send() {
  local file="$SESSIONS/$1/$2.request"
  python3 -c '
import json, sys
tool, message = (sys.argv[1:] + ["", ""])[:2]
print(json.dumps({"tool": tool, "arguments": {"message": message} if message else {}} if tool else {}))' \
    "${@:3}" >"$file.tmp" && mv "$file.tmp" "$file"
}

# session_result <session> <call> [seconds]: print the answer. Fails when there
# is none in time or the call failed.
session_result() {
  local file="$SESSIONS/$1/$2.result"
  wait_for "${3:-30}" test -s "$file" || { echo "no answer within ${3:-30}s"; return 1; }
  python3 -c '
import json, sys
d = json.load(open(sys.argv[1]))
print(d["text"])
sys.exit(0 if d["ok"] is True else 1)' "$file"
}

session_call() { session_send "$@" && session_result "$1" "$2"; }

# session_close <session>: disconnect the way a client that quits does.
session_close() {
  touch "$SESSIONS/$1/close"
  wait_for 20 grep -q '"ok"' "$SESSIONS/$1/session.log" && grep -q '"ok": true' "$SESSIONS/$1/session.log"
}

# open_clients <idle-entry.json> <busy-entry.json>: connect both clients and
# start the long call. Sets OLD_DAEMON and LONG_ANSWER.
open_clients() {
  local got
  # A call is cut off after 30 seconds by default, which is less than an update
  # and the relaunch after it can take.
  python3 - "$DATA_DIR/registry.json" "$SERVER_ID" <<'PY' || { fail "clients connected before the update" "could not raise the mock server's time limit"; return 1; }
import json, os, sys
path, server_id = sys.argv[1:]
registry = json.load(open(path))
[server] = [s for s in registry["servers"] if s["id"] == server_id]
server["requestTimeoutMs"] = 15 * 60 * 1000
with open(path + ".acceptance", "w") as f:
    json.dump(registry, f, indent=2)
os.replace(path + ".acceptance", path)
PY
  if ! session_open idle "$1" || ! session_open busy "$2"; then
    fail "clients connected before the update" "$(tail -c 300 "$SESSIONS"/*/session.log | tr '\n' ' ')"
    return 1
  fi
  got="$(session_call idle before mock__check_secret)"
  OLD_DAEMON="$(daemon_pids)"
  if [[ "$got" != "token matches" || ! "$OLD_DAEMON" =~ ^[0-9]+$ ]]; then
    fail "clients connected before the update" "check_secret said \"$got\"; gateways: ${OLD_DAEMON:-none}"
    return 1
  fi
  pass "clients connected before the update" "two, sharing gateway pid $OLD_DAEMON"
  LONG_ANSWER="held-$(uuidgen)"
  rm -f "$MOCK_DIR/holding" "$MOCK_DIR/release-hold"
  session_send busy long mock__hold "$LONG_ANSWER"
  if wait_for 30 test -e "$MOCK_DIR/holding"; then
    pass "a long call is running before the update"
  else
    fail "a long call is running before the update" "it never reached the server: $(session_result busy long 1)"
    return 1
  fi
}

# idle_client_check <check-name> <call>: the idle client gets the answer to a
# new call, on the connection and gateway it has had all along.
idle_client_check() {
  local want got
  want="idle-$(uuidgen)"
  got="$(session_call idle "$2" mock__echo "$want")"
  if [[ "$got" == "$want" ]] && running "$OLD_DAEMON"; then
    pass "$1" "same connection, same gateway pid $OLD_DAEMON"
  else
    fail "$1" "answer: $got; gateway pid $OLD_DAEMON $(running "$OLD_DAEMON" && echo running || echo gone)"
  fi
}

# long_call_check <check-name>: the call was still open until now; release it
# and compare the answer.
long_call_check() {
  local got
  if [[ -e "$SESSIONS/busy/long.result" ]]; then
    fail "$1" "it ended before it was released: $(session_result busy long 1)"
    return 1
  fi
  touch "$MOCK_DIR/release-hold"
  got="$(session_result busy long)"
  if [[ "$got" == "$LONG_ANSWER" ]]; then pass "$1" "right answer"; else fail "$1" "answer: $got"; fi
}

# close_clients: disconnect one client, then the other. The gateway keeps serving
# the one that is left.
close_clients() {
  local want got
  session_close idle || fail "idle client disconnects cleanly" "$(tail -c 300 "$SESSIONS/idle/session.log" | tr '\n' ' ')"
  want="last-$(uuidgen)"
  got="$(session_call busy last mock__echo "$want")"
  if [[ "$got" == "$want" ]] && running "$OLD_DAEMON"; then
    pass "gateway keeps serving the client that is left" "pid $OLD_DAEMON"
  else
    fail "gateway keeps serving the client that is left" "answer: $got"
  fi
  session_close busy || fail "busy client disconnects cleanly" "$(tail -c 300 "$SESSIONS/busy/session.log" | tr '\n' ' ')"
}

# expect_refusal <version> <app-pid>: a version with the known bug must refuse
# the update, and say so, while the clients are connected. Then disconnect them
# so the update can go ahead.
expect_refusal() {
  local version="$1" pid="$2" name="v$1 refuses to update while a client is connected (known bug, #1580)"
  local seen="$EVIDENCE/logs/update-refused.txt" i refused=0
  for ((i = 0; i < 240; i++)); do
    TPUI_TIMEOUT=20 tpui find "$pid" "Update failed" >"$seen" 2>&1 && { refused=1; break; }
    [[ "$(version_of)" == "$version" && "$(app_pid)" == "$pid" ]] || break
    sleep 0.5
  done
  shot "update-refused" >/dev/null
  if [[ $refused -eq 1 && "$(version_of)" == "$version" && "$(app_pid)" == "$pid" ]] &&
    grep -q "Could not safely prepare gateway shutdown" "$seen" && grep -q "installation did not start" "$seen"; then
    pass "$name" "$(head -n 1 "$seen")"
  else
    fail "$name" "installed version $(version_of), app pid $(app_pid) (was $pid), message: $(head -c 300 "$seen" | tr '\n' ' ')"
    return 1
  fi
  idle_client_check "idle client still gets answers after the refusal" refused
  long_call_check "long call finishes after the refusal"
  close_clients
  untested "clients connected during the update" "v$version only updates once they disconnect; covered when updating from a version after $LAST_REFUSING"
  untested "old gateway reads the keychain after its app was replaced" "needs a client connected during the update; covered when updating from a version after $LAST_REFUSING"
  # Only a new failure may count against the next attempt.
  ui_gone "Update failed" 60 || fail "the refusal message goes away" "still shown after 60s"
}

# clients_kept_check <entry.json> <version>: after the update and relaunch.
clients_kept_check() {
  local entry="$1" version="$2" out="$EVIDENCE/logs/tool-call-new-connection.json" got others
  wait_for $((CLEANUP_SECS * 2)) startup_cleanup_done
  idle_client_check "idle client still gets answers after the update" after

  tool_call "$entry" check_secret "$out"
  got="$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["steps"][0]["initialize"]["version"])' "$out" 2>/dev/null)"
  others="$(daemon_pids | grep -vx "$OLD_DAEMON" | tr '\n' ' ')"
  if [[ "$got" == "$version" && -n "$others" ]] && running "$OLD_DAEMON"; then
    pass "a new connection gets the new version" "v$got from gateway pid ${others% }, beside the old pid $OLD_DAEMON; $TOOL_CALL_DETAIL"
  else
    fail "a new connection gets the new version" "v${got:-unknown}; other gateways: ${others:-none}; $TOOL_CALL_DETAIL"
  fi
  long_call_check "long call finishes with the right answer after the update"
  fresh_secret_check
  close_clients
  # Only a gateway whose app was replaced leaves at once. Any other stays for five
  # minutes in case a client returns, so a refused update does not check this.
  if wait_for 20 bash -c "! ps -p $OLD_DAEMON"; then
    pass "old gateway exits once its last client disconnects" "pid $OLD_DAEMON"
  else
    fail "old gateway exits once its last client disconnects" "pid $OLD_DAEMON still running after 20s"
  fi
}

# fresh_secret_check: the old gateway, whose app is no longer on disk, reads a
# secret that did not exist until after the update. Nothing it cached or read
# earlier can produce that value, so a match proves a new keychain read.
fresh_secret_check() {
  local name="old gateway reads the keychain after its app was replaced" dir="$HOME/mcp-servers-after-update"
  local file="$SECRET_FILE-after-update" i got listed=0
  (umask 077 && printf 'tp-acceptance-%s' "$(uuidgen)" >"$file")
  mkdir -p "$dir"
  cp "$_UI_HERE/mock-mcp.mjs" "$dir/mock-mcp.mjs"
  printf '%s' "$file" >"$dir/expected-token-path"
  if ! ui_add_mock_server "Fresh" "$(command -v node)" "$dir/mock-mcp.mjs" "$(cat "$file")" after-update; then
    fail "$name" "could not add a server through the updated app"
    return 1
  fi
  for ((i = 0; i < 60; i++)); do
    session_call idle "list-$i" | grep -qx fresh__check_secret && { listed=1; break; }
    sleep 1
  done
  if [[ $listed -eq 0 ]]; then
    fail "$name" "the old gateway never listed the server added after the update"
    return 1
  fi
  got="$(session_call idle fresh fresh__check_secret)"
  # The server that answered must be one the old gateway started itself.
  if [[ "$got" == "token matches" ]] &&
    ps -axo ppid=,command= | grep -F "$dir/mock-mcp.mjs" | awk '{print $1}' | grep -qx "$OLD_DAEMON"; then
    pass "$name" "gateway pid $OLD_DAEMON started a server with a token saved after the update"
  else
    fail "$name" "check_secret said \"$got\"; server parents: $(ps -axo ppid=,command= | grep -F "$dir/mock-mcp.mjs" | grep -v grep | awk '{print $1}' | tr '\n' ' ')"
  fi
  no_prompt_check "after the old gateway read the keychain"
}
