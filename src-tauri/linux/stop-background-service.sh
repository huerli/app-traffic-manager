#!/bin/sh
# Stop Flow background service instances before installing, upgrading, or removing the .deb package.
# Never fail package operations if no user session or service is running.

UNIT="rustdesk-clash-bypass.service"

# Collect ancestor PIDs so an in-app pkexec/apt-get update launched by Flow itself
# is not terminated mid-install (it exits cleanly right after apt-get completes).
ANCESTORS=" $$ "
cur=$$
while [ -n "$cur" ] && [ "$cur" -gt 1 ] 2>/dev/null; do
  ppid="$(awk '/^PPid:/{print $2; exit}' "/proc/$cur/status" 2>/dev/null || true)"
  [ -n "$ppid" ] || break
  case "$ANCESTORS" in
    *" $ppid "*) break ;;
  esac
  ANCESTORS="${ANCESTORS}${ppid} "
  cur="$ppid"
done

run_as_user() {
  target_user="$1"
  target_cmd="$2"
  if command -v runuser >/dev/null 2>&1; then
    runuser -u "$target_user" -- /bin/sh -c "$target_cmd"
  else
    su -s /bin/sh "$target_user" -c "$target_cmd"
  fi
}

# Stop systemd user service for active user sessions (so Restart=on-failure does not respawn it).
if command -v systemctl >/dev/null 2>&1; then
  for runtime_dir in /run/user/*; do
    [ -d "$runtime_dir" ] || continue
    uid="${runtime_dir##*/}"
    case "$uid" in
      ''|*[!0-9]*) continue ;;
    esac
    [ -S "$runtime_dir/bus" ] || continue
    user="$(id -nu "$uid" 2>/dev/null || true)"
    [ -n "$user" ] || continue

    main_pid="$(run_as_user "$user" "XDG_RUNTIME_DIR='$runtime_dir' DBUS_SESSION_BUS_ADDRESS='unix:path=$runtime_dir/bus' systemctl --user show -p MainPID --value '$UNIT' 2>/dev/null" 2>/dev/null || true)"
    case "$ANCESTORS" in
      *" $main_pid "*) continue ;;
    esac

    run_as_user "$user" "XDG_RUNTIME_DIR='$runtime_dir' DBUS_SESSION_BUS_ADDRESS='unix:path=$runtime_dir/bus' systemctl --user stop '$UNIT' >/dev/null 2>&1" >/dev/null 2>&1 || true
  done
fi

# Stop any remaining standalone Flow background service processes.
stopped=""
for proc_dir in /proc/[0-9]*; do
  pid="${proc_dir##*/}"
  case "$ANCESTORS" in
    *" $pid "*) continue ;;
  esac
  [ -r "$proc_dir/cmdline" ] || continue
  arg0="$(tr '\0' '\n' < "$proc_dir/cmdline" 2>/dev/null | head -n 1 || true)"
  case "$arg0" in
    */flow-traffic-manager|flow-traffic-manager)
      cmdline=" $(tr '\0' ' ' < "$proc_dir/cmdline" 2>/dev/null || true) "
      case "$cmdline" in
        *" --service "*)
          kill -TERM "$pid" 2>/dev/null || true
          stopped="${stopped} ${pid}"
          ;;
      esac
      ;;
    */flow-backend|flow-backend)
      kill -TERM "$pid" 2>/dev/null || true
      stopped="${stopped} ${pid}"
      ;;
  esac
done

if [ -n "$stopped" ]; then
  sleep 1
  for pid in $stopped; do
    if kill -0 "$pid" 2>/dev/null; then
      kill -KILL "$pid" 2>/dev/null || true
    fi
  done
fi

exit 0
