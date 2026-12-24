use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    net::{IpAddr, TcpStream, ToSocketAddrs, UdpSocket},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};
#[cfg(any(windows, test))]
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

// Retry indefinitely without hammering an unavailable SSH server.
const RECONNECT_DELAY: Duration = Duration::from_secs(5);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;
#[cfg(any(windows, test))]
const WINGET_OPENSSH_ARGS: [&str; 6] = [
    "install",
    "--id",
    "Microsoft.OpenSSH.Preview",
    "-e",
    "--accept-package-agreements",
    "--accept-source-agreements",
];
#[cfg(windows)]
static OPENSSH_INSTALLING: AtomicBool = AtomicBool::new(false);

#[cfg(any(windows, test))]
struct OpenSshInstallLock(&'static AtomicBool);

#[cfg(any(windows, test))]
impl OpenSshInstallLock {
    fn try_acquire(flag: &'static AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self(flag))
    }
}

#[cfg(any(windows, test))]
impl Drop for OpenSshInstallLock {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(any(windows, test))]
fn windows_ssh_candidates(
    program_files: Option<&OsStr>,
    system_root: Option<&OsStr>,
) -> Vec<PathBuf> {
    [
        (program_files, &["OpenSSH", "ssh.exe"][..]),
        (system_root, &["System32", "OpenSSH", "ssh.exe"][..]),
    ]
    .into_iter()
    .filter_map(|(base, suffix)| {
        let base = base.filter(|value| !value.is_empty())?;
        let mut path = PathBuf::from(base);
        if !path.is_absolute() {
            return None;
        }
        for part in suffix {
            path.push(part);
        }
        Some(path)
    })
    .collect()
}

#[cfg(any(windows, test))]
fn find_existing_file(candidates: &[PathBuf]) -> Option<&Path> {
    candidates
        .iter()
        .map(PathBuf::as_path)
        .find(|path| path.is_file())
}

#[cfg(any(windows, test))]
fn command_with_program(program: &Path, template: &Command) -> Command {
    let mut command = Command::new(program);
    command.args(template.get_args());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(windows)]
fn spawn_winget_installer() -> io::Result<Session> {
    use std::os::windows::process::CommandExt;

    let mut command = Command::new("winget");
    command
        .args(WINGET_OPENSSH_ARGS)
        .creation_flags(CREATE_NO_WINDOW);
    match Session::spawn_process(&mut command, Process::OpenSshInstaller) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(fallback) = dirs::data_local_dir()
                .map(|dir| dir.join("Microsoft").join("WindowsApps").join("winget.exe"))
                .filter(|path| path.is_absolute() && path.is_file())
            {
                let mut fallback_command = command_with_program(&fallback, &command);
                return Session::spawn_process(&mut fallback_command, Process::OpenSshInstaller);
            }
            Err(error)
        }
        result => result,
    }
}

// Cleanup is requested only when forwarding fails, and targets stale tunnels or loopback proxies on this port.
const REMOTE_WATCHDOG: &str = r#"exec bash -c '
parent=$PPID
[ "$parent" -gt 1 ] && kill -0 "$parent" || exit 1
command -v ps >/dev/null || exit 1
cleanup_remote_port() {
    port=$1
    mode=${2:-public}
    if [ "$port" = "${SSH_CONNECTION##* }" ]; then
        printf "%s\n" "Refusing to stop the SSH server listening on port $port." >&2
        return 1
    fi
    local -a run_priv=()
    local has_priv=0
    if [ "$(id -u)" -eq 0 ]; then
        has_priv=1
    elif command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
        run_priv=(sudo -n)
        has_priv=1
    fi
    in_list() {
        local needle=$1 item
        shift
        for item in "$@"; do
            [ "$item" = "$needle" ] && return 0
        done
        return 1
    }
    is_loopback_socket_proxy() {
        local cmd=$1 i=1 tok target
        local -a words
        read -r -a words <<< "$cmd"
        [ "${#words[@]}" -ge 2 ] || return 1
        case "${words[0]}" in
            systemd-socket-proxyd|*/systemd-socket-proxyd) ;;
            *) return 1 ;;
        esac
        while [ "$i" -lt "${#words[@]}" ]; do
            tok=${words[$i]}
            case "$tok" in
                --) i=$((i + 1)); break ;;
                --exit-idle-time|--connections-max|-c) i=$((i + 2)); continue ;;
                -*) i=$((i + 1)); continue ;;
                *) break ;;
            esac
        done
        [ "$i" -eq $((${#words[@]} - 1)) ] || return 1
        target=${words[$i]}
        case "$target" in
            "127.0.0.1:$port"|"localhost:$port"|"[::1]:$port"|"::1:$port") return 0 ;;
            *) return 1 ;;
        esac
    }
    is_loopback_socat() {
        local cmd=$1 i=1 tok lower has_listen=0 has_target=0 pos=0 opts_done=0
        local re_listen="^tcp[46]?-(listen|l):${port}(,|$)"
        local re_target="^tcp[46]?:(127\.0\.0\.1|localhost|\[::1\]):${port}(,|$)"
        local -a words
        read -r -a words <<< "$cmd"
        [ "${#words[@]}" -ge 3 ] || return 1
        case "${words[0]}" in
            socat|*/socat) ;;
            *) return 1 ;;
        esac
        while [ "$i" -lt "${#words[@]}" ]; do
            tok=${words[$i]}
            if [ "$opts_done" -eq 0 ]; then
                case "$tok" in
                    --) opts_done=1; i=$((i + 1)); continue ;;
                    -[bTLlt]) i=$((i + 2)); continue ;;
                    -*) i=$((i + 1)); continue ;;
                esac
            fi
            pos=$((pos + 1))
            lower=$(printf "%s" "$tok" | tr "[:upper:]" "[:lower:]")
            if [[ "$lower" =~ $re_listen ]]; then
                has_listen=1
            elif [[ "$lower" =~ $re_target ]]; then
                has_target=1
            else
                return 1
            fi
            i=$((i + 1))
        done
        [ "$pos" -eq 2 ] && [ "$has_listen" -eq 1 ] && [ "$has_target" -eq 1 ]
    }
    service_exec_matches() {
        local unit=$1 matcher=$2 out prop argv exec_seen=0 exec_ok=1
        out=$(systemctl show -p ExecStart "$unit" 2>/dev/null) || return 1
        while IFS= read -r prop; do
            case "$prop" in
                ExecStart=*)
                    exec_seen=1
                    if [[ "$prop" == *"argv[]="* ]]; then
                        argv=${prop#*argv\[\]=}
                        argv=${argv%% ; *}
                        "$matcher" "$argv" || exec_ok=0
                    else
                        exec_ok=0
                    fi ;;
            esac
        done <<< "$out"
        [ "$exec_seen" -eq 1 ] && [ "$exec_ok" -eq 1 ]
    }
    cgroup_service_unit() {
        local cgfile="${proc_root:-/proc}/$1/cgroup" cgline unit=
        [ -r "$cgfile" ] || return 1
        while IFS= read -r cgline; do
            case "$cgline" in
                */*.service) unit=${cgline##*/} ;;
            esac
        done < "$cgfile"
        [ -n "$unit" ] && printf "%s\n" "$unit"
    }
    local -a pids=() kill_pids=() proxy_pids=() socket_units=() socket_services=() proxy_services=()
    local sockets_checked=0 sockets_status=1
    find_systemd_proxy_units() {
        if [ "$sockets_checked" -eq 1 ]; then
            return "$sockets_status"
        fi
        sockets_checked=1
        if ! command -v systemctl >/dev/null 2>&1; then
            sockets_status=1
            return 1
        fi
        local s_listing s_line listen unit activates show_out prop listen_val triggers has_tcp_port other_listen
        local found_any=0
        s_listing=$(systemctl list-sockets --no-legend --no-pager 2>/dev/null) || {
            sockets_status=1
            return 1
        }
        while IFS= read -r s_line; do
            [ -n "$s_line" ] || continue
            read -r listen unit activates _ <<< "$s_line"
            case "$listen" in
                /*|@*) continue ;;
                "$port"|*":$port") ;;
                *) continue ;;
            esac
            if [ "$mode" = private ]; then
                case "$listen" in
                    "127.0.0.1:$port"|"0.0.0.0:$port"|"*:$port"|"[::]:$port"|"[::ffff:127.0.0.1]:$port"|"[::ffff:0.0.0.0]:$port"|"$port") ;;
                    *) continue ;;
                esac
            fi
            case "$unit" in
                *.socket) ;;
                *) continue ;;
            esac
            show_out=$(systemctl show -p Listen,Triggers "$unit" 2>/dev/null) || continue
            has_tcp_port=0
            other_listen=0
            triggers=
            while IFS= read -r prop; do
                case "$prop" in
                    Listen=*)
                        listen_val=${prop#Listen=}
                        case "$listen_val" in
                            "$port (Stream)"|*":$port (Stream)") has_tcp_port=1 ;;
                            *) other_listen=1 ;;
                        esac ;;
                    Triggers=*)
                        triggers=${prop#Triggers=} ;;
                esac
            done <<< "$show_out"
            [ "$has_tcp_port" -eq 1 ] || continue
            found_any=1
            case "$unit" in
                ssh.socket|sshd.socket)
                    printf "%s\n" "Refusing to stop the main SSH server ($unit)." >&2
                    sockets_status=2
                    return 2 ;;
            esac
            if [ "$other_listen" -ne 0 ]; then
                printf "%s\n" "Port $port belongs to a non-tunnel process; automatic cleanup refused (systemd socket $unit)." >&2
                sockets_status=2
                return 2
            fi
            if [ -z "$activates" ] || [ "$activates" = "-" ]; then
                activates=$triggers
            fi
            case "$activates" in
                *" "*|""|-)
                    printf "%s\n" "Port $port belongs to a non-tunnel process; automatic cleanup refused (systemd socket $unit)." >&2
                    sockets_status=2
                    return 2 ;;
                *.service) ;;
                *)
                    printf "%s\n" "Port $port belongs to a non-tunnel process; automatic cleanup refused (systemd socket $unit)." >&2
                    sockets_status=2
                    return 2 ;;
            esac
            if ! service_exec_matches "$activates" is_loopback_socket_proxy; then
                printf "%s\n" "Port $port belongs to a non-tunnel process; automatic cleanup refused (systemd unit $unit -> $activates)." >&2
                sockets_status=2
                return 2
            fi
            if ! in_list "$unit" "${socket_units[@]}"; then
                socket_units+=("$unit")
                socket_services+=("$activates")
            fi
        done <<< "$s_listing"
        if [ "$found_any" -eq 1 ]; then
            sockets_status=0
        else
            sockets_status=1
        fi
        return "$sockets_status"
    }
    local listing line local_addr rest matched_listing=0 pid
    if command -v ss >/dev/null; then
        listing=$("${run_priv[@]}" ss -H -ltnp "sport = :$port") || return 1
        while IFS= read -r line; do
            [ -n "$line" ] || continue
            read -r _ _ _ local_addr _ <<< "$line"
            if [ "$mode" = private ]; then
                case "$local_addr" in
                    "127.0.0.1:$port"|"127.0.0.1%"*":$port"|"0.0.0.0:$port"|"*:$port"|"[::]:$port"|"[::ffff:127.0.0.1]:$port"|"[::ffff:0.0.0.0]:$port") ;;
                    *) continue ;;
                esac
            fi
            matched_listing=1
            rest=$line
            while [[ $rest =~ pid=([0-9]+) ]]; do
                in_list "${BASH_REMATCH[1]}" "${pids[@]}" || pids+=("${BASH_REMATCH[1]}")
                rest=${rest#*"pid=${BASH_REMATCH[1]}"}
            done
        done <<< "$listing"
    elif command -v lsof >/dev/null; then
        listing=$("${run_priv[@]}" lsof -nP -t -a -iTCP:"$port" -sTCP:LISTEN)
        for pid in $listing; do
            in_list "$pid" "${pids[@]}" || pids+=("$pid")
        done
    else
        printf "%s\n" "Automatic port cleanup requires ss or lsof on the server." >&2
        return 1
    fi
    if [ "${#pids[@]}" -eq 0 ]; then
        if [ "$matched_listing" -eq 1 ]; then
            find_systemd_proxy_units
            case $? in
                0)
                    if [ "$has_priv" -ne 1 ]; then
                        printf "%s\n" "Port $port is held by legacy tunnel proxy ${socket_units[0]} (${socket_services[0]}), but automatic cleanup requires root or passwordless sudo." >&2
                        return 1
                    fi ;;
                2) return 1 ;;
                *)
                    printf "%s\n" "No listener PID could be identified on port $port. Check server permissions and forwarding policy." >&2
                    return 1 ;;
            esac
        else
            printf "%s\n" "No listener PID could be identified on port $port. Check server permissions and forwarding policy." >&2
            return 1
        fi
    fi
    # Validate every listener before stopping anything so a shared port with a real service is untouched.
    local process svc rc
    for pid in "${pids[@]}"; do
        if ! [[ $pid =~ ^[0-9]+$ ]] || [ "$pid" -lt 1 ] || [ "$pid" -eq "$parent" ]; then
            printf "%s\n" "Refusing to stop an invalid or current SSH process." >&2
            return 1
        fi
        if [ "$pid" -eq 1 ]; then
            find_systemd_proxy_units
            rc=$?
            if [ "$rc" -eq 0 ]; then
                continue
            elif [ "$rc" -eq 2 ]; then
                return 1
            else
                printf "%s\n" "Refusing to stop an invalid or current SSH process." >&2
                return 1
            fi
        fi
        process=$(ps -ww -p "$pid" -o args=) || continue
        case "$process" in
            *"[listener]"*|sshd:\ /*|sshd-session:\ /*)
                printf "%s\n" "Refusing to stop the main SSH server." >&2
                return 1 ;;
            sshd:\ *|sshd-session:\ *)
                kill_pids+=("$pid") ;;
            *)
                if is_loopback_socket_proxy "$process"; then
                    find_systemd_proxy_units
                    rc=$?
                    if [ "$rc" -eq 2 ]; then
                        return 1
                    fi
                    svc=$(cgroup_service_unit "$pid" || true)
                    if [ -n "$svc" ] && in_list "$svc" "${socket_services[@]}"; then
                        :
                    elif [ -n "$svc" ] && [ "$svc" != ssh.service ] && [ "$svc" != sshd.service ] && command -v systemctl >/dev/null 2>&1 && service_exec_matches "$svc" is_loopback_socket_proxy; then
                        in_list "$svc" "${proxy_services[@]}" || proxy_services+=("$svc")
                    elif [ "${#socket_units[@]}" -gt 0 ] && [ ! -r "${proc_root:-/proc}/$pid/cgroup" ]; then
                        :
                    else
                        proxy_pids+=("$pid")
                    fi
                elif is_loopback_socat "$process"; then
                    svc=$(cgroup_service_unit "$pid" || true)
                    if [ -n "$svc" ] && [ "$svc" != ssh.service ] && [ "$svc" != sshd.service ] && command -v systemctl >/dev/null 2>&1 && service_exec_matches "$svc" is_loopback_socat; then
                        in_list "$svc" "${proxy_services[@]}" || proxy_services+=("$svc")
                    else
                        proxy_pids+=("$pid")
                    fi
                else
                    printf "%s\n" "Port $port belongs to a non-tunnel process; automatic cleanup refused (pid $pid: ${process:0:200})." >&2
                    return 1
                fi ;;
        esac
    done
    if [ "${#socket_units[@]}" -gt 0 ] || [ "${#proxy_services[@]}" -gt 0 ]; then
        if [ "$has_priv" -ne 1 ]; then
            printf "%s\n" "Port $port is held by a legacy systemd tunnel proxy, but automatic cleanup requires root or passwordless sudo." >&2
            return 1
        fi
        local idx sock
        for ((idx = 0; idx < ${#socket_units[@]}; idx++)); do
            sock=${socket_units[$idx]}
            svc=${socket_services[$idx]}
            "${run_priv[@]}" systemctl stop "$sock" || return 1
            if [ -n "$svc" ]; then
                "${run_priv[@]}" systemctl stop "$svc" || return 1
            fi
            "${run_priv[@]}" systemctl disable "$sock" >/dev/null 2>&1 || true
            if [ -n "$svc" ]; then
                "${run_priv[@]}" systemctl disable "$svc" >/dev/null 2>&1 || true
            fi
            printf "%s\n" "Stopped and disabled legacy tunnel proxy $sock ($svc) on remote port $port."
        done
        for svc in "${proxy_services[@]}"; do
            "${run_priv[@]}" systemctl stop "$svc" || return 1
            "${run_priv[@]}" systemctl disable "$svc" >/dev/null 2>&1 || true
            printf "%s\n" "Stopped and disabled legacy tunnel proxy $svc on remote port $port."
        done
    fi
    for pid in "${kill_pids[@]}"; do
        "${run_priv[@]}" kill -TERM "$pid" || return 1
        printf "%s\n" "Stopped old SSH tunnel $pid on remote port $port."
    done
    for pid in "${proxy_pids[@]}"; do
        "${run_priv[@]}" kill -0 "$pid" 2>/dev/null || continue
        "${run_priv[@]}" kill -TERM "$pid" || return 1
        printf "%s\n" "Stopped legacy tunnel proxy $pid on remote port $port."
    done
}
reload_sshd() {
    if command -v systemctl >/dev/null 2>&1; then
        if "${run_priv[@]}" systemctl is-active --quiet ssh.service 2>/dev/null; then
            "${run_priv[@]}" systemctl reload ssh.service && return 0
        elif "${run_priv[@]}" systemctl is-active --quiet sshd.service 2>/dev/null; then
            "${run_priv[@]}" systemctl reload sshd.service && return 0
        elif "${run_priv[@]}" systemctl is-active --quiet ssh.socket 2>/dev/null || "${run_priv[@]}" systemctl is-active --quiet sshd.socket 2>/dev/null; then
            return 0
        fi
    fi
    if command -v service >/dev/null 2>&1; then
        "${run_priv[@]}" service ssh reload 2>/dev/null && return 0
        "${run_priv[@]}" service sshd reload 2>/dev/null && return 0
    fi
    if command -v rc-service >/dev/null 2>&1; then
        "${run_priv[@]}" rc-service sshd reload 2>/dev/null && return 0
    fi
    for pidfile in /run/sshd.pid /var/run/sshd.pid; do
        if [ -r "$pidfile" ]; then
            sshd_pid=$(cat "$pidfile")
            if [[ $sshd_pid =~ ^[0-9]+$ ]] && [ "$sshd_pid" -gt 1 ]; then
                "${run_priv[@]}" kill -HUP "$sshd_pid" && return 0
            fi
        fi
    done
    return 1
}
ensure_gateway_ports() {
    sshd_config=${sshd_config:-/etc/ssh/sshd_config}
    sshd_config_dir=${sshd_config_dir:-/etc/ssh/sshd_config.d}
    sshd_bin=$(PATH="$PATH:/usr/sbin:/sbin" command -v sshd || true)
    if [ -z "$sshd_bin" ]; then
        printf "%s\n" "Could not check GatewayPorts automatically: sshd not found on the server." >&2
        return 0
    fi
    run_priv=()
    if [ "$(id -u)" -ne 0 ]; then
        if command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
            run_priv=(sudo -n)
        else
            if ! grep -Eiq "^[[:space:]]*GatewayPorts[[:space:]]+(clientspecified|yes)([[:space:]]|$)" "$sshd_config" "$sshd_config_dir"/*.conf 2>/dev/null; then
                printf "%s\n" "Public access requested, but automatic GatewayPorts setup requires root or passwordless sudo." >&2
            fi
            return 0
        fi
    fi
    get_gateway_ports() {
        "${run_priv[@]}" "$sshd_bin" -T 2>/dev/null | while IFS= read -r line; do
            case "$line" in
                [Gg][Aa][Tt][Ee][Ww][Aa][Yy][Pp][Oo][Rr][Tt][Ss]" "*)
                    printf "%s\n" "${line#* }"
                    break ;;
            esac
        done
    }
    case "$(get_gateway_ports)" in
        [Cc][Ll][Ii][Ee][Nn][Tt][Ss][Pp][Ee][Cc][Ii][Ff][Ii][Ee][Dd]|[Yy][Ee][Ss])
            return 0 ;;
        [Nn][Oo]) ;;
        *)
            printf "%s\n" "Could not read effective GatewayPorts setting from sshd -T." >&2
            return 0 ;;
    esac
    updated=0
    dropin="$sshd_config_dir/00-ssh-tunnel-plus-gateway-ports.conf"
    if [ -d "$sshd_config_dir" ] && grep -Eiq "^[[:space:]]*Include[[:space:]].*sshd_config\.d" "$sshd_config" 2>/dev/null; then
        if printf "%s\n" "GatewayPorts clientspecified" | "${run_priv[@]}" tee "$dropin" >/dev/null && "${run_priv[@]}" chmod 644 "$dropin"; then
            if "${run_priv[@]}" "$sshd_bin" -t 2>/dev/null && [[ "$(get_gateway_ports)" =~ ^([Cc][Ll][Ii][Ee][Nn][Tt][Ss][Pp][Ee][Cc][Ii][Ff][Ii][Ee][Dd]|[Yy][Ee][Ss])$ ]]; then
                updated=1
            else
                "${run_priv[@]}" rm -f "$dropin" 2>/dev/null || true
            fi
        fi
    fi
    if [ "$updated" -eq 0 ] && [ -f "$sshd_config" ]; then
        backup=$(mktemp) && candidate=$(mktemp) || {
            printf "%s\n" "Could not create temporary files to update GatewayPorts." >&2
            return 0
        }
        chmod 600 "$backup" "$candidate"
        if "${run_priv[@]}" cat "$sshd_config" > "$backup"; then
            replaced=0
            in_match=0
            {
                while IFS= read -r line || [ -n "$line" ]; do
                    if [ "$in_match" -eq 0 ] && [[ "$line" =~ ^[[:space:]]*[Mm][Aa][Tt][Cc][Hh]([[:space:]]|=) ]]; then
                        in_match=1
                    fi
                    if [ "$in_match" -eq 0 ] && [ "$replaced" -eq 0 ] && [[ "$line" =~ ^[[:space:]]*[Gg][Aa][Tt][Ee][Ww][Aa][Yy][Pp][Oo][Rr][Tt][Ss]([[:space:]]|=) ]]; then
                        printf "%s\n" "GatewayPorts clientspecified"
                        replaced=1
                    else
                        printf "%s\n" "$line"
                    fi
                done < "$backup"
            } > "$candidate"
            if [ "$replaced" -eq 0 ]; then
                {
                    printf "%s\n" "GatewayPorts clientspecified"
                    cat "$backup"
                } > "$candidate"
            fi
            if "${run_priv[@]}" tee "$sshd_config" < "$candidate" >/dev/null \
                && "${run_priv[@]}" "$sshd_bin" -t 2>/dev/null \
                && [[ "$(get_gateway_ports)" =~ ^([Cc][Ll][Ii][Ee][Nn][Tt][Ss][Pp][Ee][Cc][Ii][Ff][Ii][Ee][Dd]|[Yy][Ee][Ss])$ ]]; then
                updated=1
            else
                "${run_priv[@]}" tee "$sshd_config" < "$backup" >/dev/null 2>&1 || true
            fi
        fi
        rm -f "$backup" "$candidate"
    fi
    if [ "$updated" -eq 0 ]; then
        printf "%s\n" "Could not enable GatewayPorts clientspecified automatically. Update sshd_config and reload sshd on the server." >&2
        return 0
    fi
    if reload_sshd; then
        printf "%s\n" "Enabled GatewayPorts clientspecified on the SSH server and reloaded sshd. Reconnecting to bind the public port."
        return 2
    else
        printf "%s\n" "Updated GatewayPorts clientspecified, but could not reload sshd automatically. Reload sshd on the server, then reconnect." >&2
        return 0
    fi
}
if [ "$2" = public ]; then
    ensure_gateway_ports
    if [ "$?" -eq 2 ]; then
        exit 0
    fi
fi
printf "%s\n" SSH_TUNNEL_PLUS_WATCHDOG_READY
while IFS= read -r -t 45 heartbeat; do
    if [ "$heartbeat" = cleanup ]; then
        cleanup_remote_port "$1" "$2"
        break
    fi
done
current_parent=$(ps -o ppid= -p $$) || exit 1
if [ "$current_parent" -eq "$parent" ]; then
    kill -TERM "$parent"
fi
' ssh-tunnel-plus"#;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Profile {
    pub id: u64,
    pub name: String,
    pub server: String,
    pub user: String,
    pub ssh_port: u16,
    pub identity: String,
    pub local_host: String,
    pub local_port: u16,
    pub remote_port: u16,
    pub public: bool,
    #[serde(default)]
    pub local_command: String,
    #[serde(default = "default_local_autostart")]
    pub local_autostart: bool,
    #[serde(default)]
    pub autostart: bool,
}

fn default_local_autostart() -> bool {
    true
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            server: String::new(),
            user: String::new(),
            ssh_port: 22,
            identity: String::new(),
            local_host: "127.0.0.1".into(),
            local_port: 3000,
            remote_port: 8080,
            public: false,
            local_command: String::new(),
            local_autostart: true,
            autostart: false,
        }
    }
}

impl Profile {
    pub fn stop_local_listener(&self) -> Result<(), String> {
        self.validate()?;
        let addresses: Vec<_> = (self.local_host.as_str(), 0)
            .to_socket_addrs()
            .map_err(|error| format!("Couldn’t resolve the local host: {error}"))?
            .filter(|address| UdpSocket::bind(address).is_ok())
            .map(|address| address.ip())
            .collect();
        if addresses.is_empty() {
            return Err("Only services on this computer can be stopped.".into());
        }
        if !self.local_port_is_open() {
            return Ok(());
        }

        #[cfg(unix)]
        let output = Command::new("lsof")
            .args([
                "-nP",
                "-Fptn",
                "-a",
                &format!("-iTCP:{}", self.local_port),
                "-sTCP:LISTEN",
            ])
            .output();
        #[cfg(windows)]
        let output = {
            use std::os::windows::process::CommandExt;
            let addresses = addresses
                .iter()
                .map(|address| {
                    format!(
                        "'{address}', '{}'",
                        if address.is_ipv4() { "0.0.0.0" } else { "::" }
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &format!(
                    "$ErrorActionPreference='Stop'; Get-NetTCPConnection -State Listen | Where-Object {{ $_.LocalPort -eq {} -and $_.LocalAddress -in @({addresses}) }} | Select-Object -ExpandProperty OwningProcess -Unique",
                    self.local_port,
                )])
                .creation_flags(0x08000000)
                .output()
        };
        let output =
            output.map_err(|error| format!("Couldn’t find the service process: {error}"))?;
        if !output.status.success() && self.local_port_is_open() {
            return Err(format!(
                "Couldn’t find the service process: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        #[cfg(unix)]
        let mut pids = listener_pids(
            &String::from_utf8_lossy(&output.stdout),
            &addresses,
            self.local_port,
        )?;
        #[cfg(windows)]
        let mut pids = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .map(|pid| {
                pid.parse::<u32>()
                    .map_err(|_| "Invalid service process ID.".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        if pids.is_empty() && self.local_port_is_open() {
            return Err("No matching local listener found. For an IPv6 service, use its IPv6 address (for example ::1) as Local host.".into());
        }
        pids.sort_unstable();
        pids.dedup();
        if pids
            .iter()
            .any(|pid| *pid <= 1 || *pid == std::process::id())
        {
            return Err("Refusing to stop SSH Tunnel Plus or a system process.".into());
        }
        for pid in pids {
            #[cfg(unix)]
            let result = Command::new("/bin/kill")
                .args(["-KILL", "--", &pid.to_string()])
                .output();
            #[cfg(windows)]
            let result = {
                use std::os::windows::process::CommandExt;
                Command::new("taskkill.exe")
                    .args(["/F", "/PID", &pid.to_string()])
                    .creation_flags(0x08000000)
                    .output()
            };
            let result = result.map_err(|error| format!("Couldn’t stop the service: {error}"))?;
            if !result.status.success() && self.local_port_is_open() {
                return Err(format!(
                    "Couldn’t stop the service: {}",
                    String::from_utf8_lossy(&result.stderr).trim()
                ));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.local_port_is_open() {
            if Instant::now() >= deadline {
                return Err(format!(
                    "Port {} is still in use. The service may have restarted or require additional permissions.",
                    self.local_port
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    pub fn local_port_is_open(&self) -> bool {
        (self.local_host.as_str(), self.local_port)
            .to_socket_addrs()
            .is_ok_and(|addresses| {
                addresses.into_iter().any(|address| {
                    TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok()
                })
            })
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty()
            || self.name.len() > 80
            || self.name.chars().any(char::is_control)
        {
            return Err("Give the tunnel a name of 1–80 characters.".into());
        }
        for (label, host) in [
            ("SSH server", &self.server),
            ("Local host", &self.local_host),
        ] {
            if !valid_host(host) {
                return Err(format!(
                    "{label} must be a hostname or IP address, without a port."
                ));
            }
        }
        if self.user.is_empty()
            || self.user.len() > 64
            || !self
                .user
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
            || self.user.starts_with('-')
        {
            return Err("Enter a valid SSH username (letters, numbers, _, - or .).".into());
        }
        if [self.ssh_port, self.local_port, self.remote_port].contains(&0) {
            return Err("Ports must be whole numbers from 1 to 65535.".into());
        }
        if self.identity.len() > 4096 || self.identity.chars().any(char::is_control) {
            return Err("The identity file path is invalid.".into());
        }
        if self.local_command.len() > 4096 || self.local_command.chars().any(char::is_control) {
            return Err("The local service command must be one line, up to 4096 bytes.".into());
        }
        Ok(())
    }

    pub fn remote_bind(&self) -> &'static str {
        if self.public { "0.0.0.0" } else { "127.0.0.1" }
    }

    pub fn forwarding(&self) -> String {
        let local = if self.local_host.contains(':') {
            format!("[{}]", self.local_host)
        } else {
            self.local_host.clone()
        };
        format!(
            "{}:{}:{}:{}",
            self.remote_bind(),
            self.remote_port,
            local,
            self.local_port
        )
    }

    pub fn ssh_args(&self) -> Vec<String> {
        let mut args = [
            "-v",
            "-T",
            "-a",
            "-x",
            "-F",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
            "-S",
            "none",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ExitOnForwardFailure=no",
            "-o",
            "ConnectTimeout=15",
            "-o",
            "ConnectionAttempts=1",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "PermitLocalCommand=no",
            "-o",
            "ControlMaster=no",
        ]
        .map(String::from)
        .to_vec();
        if !self.identity.is_empty() {
            args.extend([
                "-i".into(),
                self.identity.clone(),
                "-o".into(),
                "IdentitiesOnly=yes".into(),
            ]);
        }
        args.extend([
            "-p".into(),
            self.ssh_port.to_string(),
            "-l".into(),
            self.user.clone(),
            "-R".into(),
            self.forwarding(),
            self.server.clone(),
            format!(
                "{REMOTE_WATCHDOG} {} {}",
                self.remote_port,
                if self.public { "public" } else { "private" }
            ),
        ]);
        args
    }
}

#[cfg(unix)]
fn listener_pids(output: &str, addresses: &[IpAddr], port: u16) -> Result<Vec<u32>, String> {
    use std::net::SocketAddr;

    let mut pids = Vec::new();
    let mut pid = None;
    let mut family = "";
    for line in output.lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = Some(
                value
                    .parse::<u32>()
                    .map_err(|_| "Invalid service process ID.")?,
            );
            family = "";
        } else if let Some(value) = line.strip_prefix('t') {
            family = value;
        } else if let Some(value) = line.strip_prefix('n') {
            let address = if value == format!("*:{port}") {
                match family {
                    "IPv4" => Some(SocketAddr::from(([0, 0, 0, 0], port))),
                    "IPv6" => Some(SocketAddr::from(([0; 8], port))),
                    _ => None,
                }
            } else {
                value.parse::<SocketAddr>().ok()
            };
            if let Some(address) = address
                && address.port() == port
                && addresses.iter().any(|target| {
                    // An IPv6-only wildcard can be unrelated to an IPv4 service on this port.
                    address.ip() == *target
                        || (address.ip().is_unspecified() && address.is_ipv4() == target.is_ipv4())
                })
                && let Some(pid) = pid
            {
                pids.push(pid);
            }
        }
    }
    Ok(pids)
}

fn valid_host(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok()
        || (!host.is_empty()
            && host.len() <= 253
            && host.split('.').all(|part| {
                !part.is_empty()
                    && part.len() <= 63
                    && !part.starts_with('-')
                    && !part.ends_with('-')
                    && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            }))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Status {
    Connecting,
    Reconnecting,
    Connected,
    Stopped,
    Failed,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting",
            Self::Reconnecting => "Reconnecting",
            Self::Connected => "Connected",
            Self::Stopped => "Stopped",
            Self::Failed => "Failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Process {
    Ssh,
    LocalService,
    #[cfg(any(windows, test))]
    OpenSshInstaller,
}

impl Process {
    fn label(self) -> &'static str {
        match self {
            Self::Ssh => "OpenSSH",
            Self::LocalService => "Local service",
            #[cfg(any(windows, test))]
            Self::OpenSshInstaller => "OpenSSH installer",
        }
    }
}

pub(crate) struct Session {
    process: Process,
    child: Option<Child>,
    receiver: Receiver<(usize, Vec<u8>)>,
    pending: [Vec<u8>; 2],
    pub status: Status,
    pub logs: VecDeque<String>,
    pub connected_at: Option<Instant>,
    launched_at: Instant,
    retry_command: Option<Command>,
    retry_at: Option<Instant>,
    heartbeat: Option<mpsc::SyncSender<&'static str>>,
    forwarding_confirmed: bool,
    watchdog_confirmed: bool,
    #[cfg(any(windows, test))]
    install_lock: Option<OpenSshInstallLock>,
    #[cfg(any(windows, test))]
    ssh_fallbacks: Vec<PathBuf>,
    #[cfg(any(windows, test))]
    waiting_for_install: Option<&'static AtomicBool>,
}

impl Session {
    pub fn start(profile: &Profile) -> Result<Self, String> {
        profile.validate()?;
        if !profile.identity.is_empty() && !std::path::Path::new(&profile.identity).is_file() {
            return Err("Identity file not found. Choose an existing private key file.".into());
        }
        let mut command = Command::new("ssh");
        command.args(profile.ssh_args());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW); // CREATE_NO_WINDOW keeps OpenSSH inside the GUI.
            let fallbacks = windows_ssh_candidates(
                std::env::var_os("ProgramFiles").as_deref(),
                std::env::var_os("SystemRoot").as_deref(),
            );
            Ok(Self::start_ssh_with_auto_install(
                command,
                fallbacks,
                &OPENSSH_INSTALLING,
                spawn_winget_installer,
            ))
        }
        #[cfg(not(windows))]
        Ok(Self::start_ssh(command))
    }

    fn failed_session(process: Process, message: String) -> Self {
        let (_, receiver) = mpsc::sync_channel(1);
        let mut session = Self {
            process,
            child: None,
            receiver,
            pending: Default::default(),
            status: Status::Failed,
            logs: VecDeque::new(),
            connected_at: None,
            launched_at: Instant::now(),
            retry_command: None,
            retry_at: None,
            heartbeat: None,
            forwarding_confirmed: false,
            watchdog_confirmed: false,
            #[cfg(any(windows, test))]
            install_lock: None,
            #[cfg(any(windows, test))]
            ssh_fallbacks: Vec::new(),
            #[cfg(any(windows, test))]
            waiting_for_install: None,
        };
        session.log(message);
        session
    }

    #[cfg(any(not(windows), test))]
    fn start_ssh(mut command: Command) -> Self {
        let mut session = match Self::spawn_process(&mut command, Process::Ssh) {
            Ok(session) => session,
            Err(error) => Self::failed_session(
                Process::Ssh,
                format!(
                    "Couldn’t start OpenSSH: {error}. Check that ssh is installed and on PATH."
                ),
            ),
        };
        session.retry_command = Some(command);
        if session.status == Status::Failed {
            session.schedule_reconnect();
        }
        session
    }

    #[cfg(any(windows, test))]
    fn spawn_ssh_or_fallback(command: &mut Command, fallbacks: &[PathBuf]) -> io::Result<Self> {
        match Self::spawn_process(command, Process::Ssh) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(path) = find_existing_file(fallbacks) else {
                    return Err(error);
                };
                let mut resolved = command_with_program(path, command);
                let session = Self::spawn_process(&mut resolved, Process::Ssh)?;
                *command = resolved;
                Ok(session)
            }
            result => result,
        }
    }

    #[cfg(any(windows, test))]
    fn start_ssh_with_auto_install(
        mut command: Command,
        fallbacks: Vec<PathBuf>,
        installing: &'static AtomicBool,
        spawn_installer: impl FnOnce() -> io::Result<Self>,
    ) -> Self {
        match Self::spawn_ssh_or_fallback(&mut command, &fallbacks) {
            Ok(mut session) => {
                session.retry_command = Some(command);
                session.ssh_fallbacks = fallbacks;
                session
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(lock) = OpenSshInstallLock::try_acquire(installing) {
                    match spawn_installer() {
                        Ok(mut installer) => {
                            installer.install_lock = Some(lock);
                            installer.retry_command = Some(command);
                            installer.ssh_fallbacks = fallbacks;
                            installer
                        }
                        Err(install_error) => Self::failed_session(
                            Process::Ssh,
                            format!(
                                "Couldn’t start OpenSSH: {error}. Automatic install failed: {install_error}. Run `winget install --id Microsoft.OpenSSH.Preview -e` manually."
                            ),
                        ),
                    }
                } else {
                    let mut session = Self::failed_session(
                        Process::Ssh,
                        "OpenSSH not found. Waiting for the active OpenSSH installation to finish…"
                            .into(),
                    );
                    session.retry_command = Some(command);
                    session.ssh_fallbacks = fallbacks;
                    session.waiting_for_install = Some(installing);
                    session.schedule_reconnect();
                    session
                }
            }
            Err(error) => {
                let mut session = Self::failed_session(
                    Process::Ssh,
                    format!(
                        "Couldn’t start OpenSSH: {error}. Check that ssh is installed and on PATH."
                    ),
                );
                session.retry_command = Some(command);
                session.ssh_fallbacks = fallbacks;
                session.schedule_reconnect();
                session
            }
        }
    }

    #[cfg(test)]
    fn spawn(mut command: Command) -> io::Result<Self> {
        Self::spawn_process(&mut command, Process::Ssh)
    }

    pub fn start_local(profile: &Profile) -> Result<Self, String> {
        profile.validate()?;
        if profile.local_command.trim().is_empty() {
            return Err("Enter a local service command first.".into());
        }
        #[cfg(target_os = "macos")]
        let mut command = Command::new("/bin/zsh");
        #[cfg(all(unix, not(target_os = "macos")))]
        let mut command = Command::new("/bin/sh");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command
                .arg("-lc")
                .arg(&profile.local_command)
                .process_group(0);
        }
        #[cfg(windows)]
        let mut command = Command::new("cmd.exe");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.args(["/D", "/S", "/C", &profile.local_command]);
            command.creation_flags(0x08000000);
        }
        command.current_dir(dirs::home_dir().ok_or("Couldn’t find your home directory.")?);
        Self::spawn_process(&mut command, Process::LocalService)
            .map_err(|error| format!("Couldn’t start the local service: {error}"))
    }

    fn spawn_process(command: &mut Command, process: Process) -> io::Result<Self> {
        let mut child = command
            .stdin(if process == Process::Ssh {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let heartbeat = child.stdin.take().map(|mut stdin| {
            let (sender, receiver) = mpsc::sync_channel::<&'static str>(1);
            std::thread::spawn(move || {
                let mut message = "alive\n";
                loop {
                    if stdin.write_all(message.as_bytes()).is_err() {
                        break;
                    }
                    // Dropping the sender stops this writer immediately, including on Disconnect.
                    match receiver.recv_timeout(HEARTBEAT_INTERVAL) {
                        Ok(command) => message = command,
                        Err(mpsc::RecvTimeoutError::Timeout) => message = "alive\n",
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
            sender
        });
        let streams: [Box<dyn Read + Send>; 2] = [
            Box::new(child.stdout.take().expect("piped stdout")),
            Box::new(child.stderr.take().expect("piped stderr")),
        ];
        let (sender, receiver) = mpsc::sync_channel(64);
        for (stream_id, mut stream) in streams.into_iter().enumerate() {
            let sender = sender.clone();
            std::thread::spawn(move || {
                let mut buffer = [0; 2048];
                loop {
                    match stream.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            if sender.send((stream_id, buffer[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            });
        }
        let mut session = Self {
            process,
            child: Some(child),
            receiver,
            pending: Default::default(),
            status: if process == Process::LocalService {
                Status::Connected
            } else {
                Status::Connecting
            },
            logs: VecDeque::new(),
            connected_at: None,
            launched_at: Instant::now(),
            retry_command: None,
            retry_at: None,
            heartbeat,
            forwarding_confirmed: false,
            watchdog_confirmed: false,
            #[cfg(any(windows, test))]
            install_lock: None,
            #[cfg(any(windows, test))]
            ssh_fallbacks: Vec::new(),
            #[cfg(any(windows, test))]
            waiting_for_install: None,
        };
        session.log(match process {
            Process::Ssh => "Starting OpenSSH. Waiting for the remote port to be confirmed.".into(),
            Process::LocalService => {
                "Local service started. Check its output for readiness.".into()
            }
            #[cfg(any(windows, test))]
            Process::OpenSshInstaller => {
                "OpenSSH not found. Installing Microsoft.OpenSSH.Preview via winget…".into()
            }
        });
        Ok(session)
    }

    fn log(&mut self, line: String) {
        if self.logs.len() == 200 {
            self.logs.pop_front();
        }
        self.logs.push_back(line);
    }

    fn line(&mut self, line: String) {
        let line: String = line
            .trim_end()
            .chars()
            .filter(|c| !c.is_control())
            .take(2048)
            .collect();
        if self.process == Process::Ssh && self.status == Status::Connecting {
            if line.starts_with("Warning: remote port forwarding failed for listen port ")
                && let Some(heartbeat) = &self.heartbeat
            {
                let _ = heartbeat.try_send("cleanup\n");
                self.log(
                    "Remote port unavailable. Cleaning up the old server tunnel before retrying."
                        .into(),
                );
            }
            self.forwarding_confirmed |= line.starts_with("debug1: remote forward success for:");
            self.watchdog_confirmed |= line == "SSH_TUNNEL_PLUS_WATCHDOG_READY";
            if self.forwarding_confirmed && self.watchdog_confirmed {
                self.status = Status::Connected;
                self.connected_at = Some(Instant::now());
                self.log("Remote forwarding and automatic session cleanup confirmed. Tunnel is connected.".into());
            }
        }
        if !line.trim().is_empty() {
            self.log(match self.process {
                Process::LocalService => format!("[Local service] {line}"),
                #[cfg(any(windows, test))]
                Process::OpenSshInstaller => format!("[OpenSSH setup] {line}"),
                Process::Ssh => line,
            });
        }
    }

    fn drain_output(&mut self) {
        // Bound both the queue and work per frame, even for a noisy SSH server.
        for _ in 0..64 {
            let (stream_id, chunk) = match self.receiver.try_recv() {
                Ok(chunk) => chunk,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    for stream_id in 0..2 {
                        if !self.pending[stream_id].is_empty() {
                            let line = std::mem::take(&mut self.pending[stream_id]);
                            self.line(String::from_utf8_lossy(&line).into_owned());
                        }
                    }
                    break;
                }
            };
            self.pending[stream_id].extend_from_slice(&chunk);
            while let Some(end) = self.pending[stream_id]
                .iter()
                .position(|&byte| byte == b'\n')
            {
                let line: Vec<_> = self.pending[stream_id].drain(..=end).collect();
                self.line(String::from_utf8_lossy(&line).into_owned());
            }
            if self.pending[stream_id].len() > 4096 {
                self.pending[stream_id].clear();
            }
        }
    }

    #[cfg(any(windows, test))]
    fn finish_openssh_install(&mut self) {
        self.drain_output();
        let Some(mut command) = self.retry_command.take() else {
            self.status = Status::Failed;
            return;
        };
        let fallbacks = std::mem::take(&mut self.ssh_fallbacks);
        match Self::spawn_ssh_or_fallback(&mut command, &fallbacks) {
            Ok(mut session) => {
                session.retry_command = Some(command);
                session.ssh_fallbacks = fallbacks;
                for line in session.logs.drain(..) {
                    self.log(line);
                }
                session.logs = std::mem::take(&mut self.logs);
                *self = session;
            }
            Err(error) => {
                self.status = Status::Failed;
                self.log(format!(
                    "Couldn’t start OpenSSH after installation: {error}. Run `winget install --id Microsoft.OpenSSH.Preview -e` manually or restart SSH Tunnel Plus."
                ));
            }
        }
    }

    pub fn poll(&mut self) {
        self.drain_output();
        if let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(Some(code)) => {
                    self.close_child();
                    #[cfg(any(windows, test))]
                    if self.process == Process::OpenSshInstaller {
                        self.log(format!("{} exited ({code}).", self.process.label()));
                        self.finish_openssh_install();
                        return;
                    }
                    self.status = if self.process == Process::LocalService && code.success() {
                        Status::Stopped
                    } else {
                        Status::Failed
                    };
                    self.log(format!("{} exited ({code}).", self.process.label()));
                }
                Err(error) => {
                    self.log(format!(
                        "Couldn’t monitor {}: {error}",
                        self.process.label()
                    ));
                    self.close_child();
                    #[cfg(any(windows, test))]
                    if self.process == Process::OpenSshInstaller {
                        self.retry_command = None;
                    }
                    self.status = Status::Failed;
                }
                Ok(None) => {}
            }
        }
        if self.process == Process::Ssh
            && self.status == Status::Connecting
            && self.launched_at.elapsed() > Duration::from_secs(45)
        {
            self.close_child();
            self.status = Status::Failed;
            self.log("Connection timed out before remote forwarding and automatic session cleanup were confirmed. The server must allow remote commands and provide Bash and ps.".into());
        }
        if self.retry_command.is_some()
            && self
                .retry_at
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            #[cfg(any(windows, test))]
            if let Some(flag) = self.waiting_for_install {
                if flag.load(Ordering::Acquire) {
                    self.retry_at = Some(Instant::now() + RECONNECT_DELAY);
                    return;
                }
                self.waiting_for_install = None;
                self.finish_openssh_install();
                return;
            }
            if let Some(command) = &mut self.retry_command {
                #[cfg(any(windows, test))]
                let spawn_result = Self::spawn_ssh_or_fallback(command, &self.ssh_fallbacks);
                #[cfg(not(any(windows, test)))]
                let spawn_result = Self::spawn_process(command, Process::Ssh);
                match spawn_result {
                    Ok(mut session) => {
                        session.retry_command = self.retry_command.take();
                        #[cfg(any(windows, test))]
                        {
                            session.ssh_fallbacks = std::mem::take(&mut self.ssh_fallbacks);
                        }
                        for line in session.logs.drain(..) {
                            self.log(line);
                        }
                        session.logs = std::mem::take(&mut self.logs);
                        *self = session;
                    }
                    Err(error) => {
                        self.log(format!("Couldn’t restart OpenSSH: {error}"));
                        self.status = Status::Failed;
                    }
                }
            }
        }
        if self.status == Status::Failed && self.retry_command.is_some() {
            self.schedule_reconnect();
        }
    }

    fn schedule_reconnect(&mut self) {
        self.connected_at = None;
        self.status = Status::Reconnecting;
        self.retry_at = Some(Instant::now() + RECONNECT_DELAY);
        self.log("Reconnecting in 5 seconds. Use Disconnect to stop retrying.".into());
    }

    pub fn active(&self) -> bool {
        self.child.is_some() || self.retry_command.is_some()
    }

    fn close_child(&mut self) {
        self.heartbeat = None;
        #[cfg(any(windows, test))]
        {
            self.install_lock = None;
        }
        if let Some(mut child) = self.child.take() {
            if self.process == Process::LocalService {
                // shortcut: foreground process trees only; use an OS service manager for daemons.
                #[cfg(unix)]
                let result = Command::new("/bin/kill")
                    .args(["-KILL", "--", &format!("-{}", child.id())])
                    .output();
                #[cfg(windows)]
                let result = {
                    use std::os::windows::process::CommandExt;
                    Command::new("taskkill.exe")
                        .args(["/F", "/T", "/PID", &child.id().to_string()])
                        .creation_flags(0x08000000)
                        .output()
                };
                match result {
                    Err(error) => {
                        self.log(format!("Couldn’t stop local service subprocesses: {error}"))
                    }
                    Ok(output)
                        if !output.status.success()
                            && child.try_wait().ok().flatten().is_none() =>
                    {
                        self.log(format!(
                            "Couldn’t stop local service subprocesses: {}",
                            String::from_utf8_lossy(&output.stderr)
                        ));
                    }
                    Ok(_) => {}
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub fn stop(&mut self) {
        if self.active() {
            self.close_child();
            self.log(format!("{} stopped.", self.process.label()));
        }
        self.retry_command = None;
        self.retry_at = None;
        self.connected_at = None;
        #[cfg(any(windows, test))]
        {
            self.waiting_for_install = None;
        }
        self.status = Status::Stopped;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_only_whether_the_local_port_accepts_connections() {
        for host in ["127.0.0.1", "::1"] {
            let Ok(listener) = std::net::TcpListener::bind((host, 0)) else {
                assert_eq!(host, "::1", "IPv4 loopback must be available");
                continue;
            };
            let p = Profile {
                local_host: "localhost".into(),
                local_port: listener.local_addr().unwrap().port(),
                ..Profile::default()
            };
            assert!(p.local_port_is_open());
            drop(listener);
            assert!(!p.local_port_is_open());
        }
    }

    pub fn profile() -> Profile {
        Profile {
            id: 1,
            name: "Development".into(),
            server: "example.com".into(),
            user: "deploy".into(),
            ..Profile::default()
        }
    }

    #[test]
    fn stops_an_external_listener_without_stopping_other_ports() {
        if std::env::var_os("SSH_TUNNEL_PLUS_TEST_LISTENER").is_some() {
            use std::io::Write;
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            println!(
                "SSH_TUNNEL_PLUS_TEST_PORT={}",
                listener.local_addr().unwrap().port()
            );
            std::io::stdout().flush().unwrap();
            loop {
                std::thread::park();
            }
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "tunnel::tests::stops_an_external_listener_without_stopping_other_ports",
                "--nocapture",
            ])
            .env("SSH_TUNNEL_PLUS_TEST_LISTENER", "1");
        let mut external = Session::spawn(command).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let port = loop {
            external.poll();
            if let Some(port) = external.logs.iter().find_map(|line| {
                line.split_once("SSH_TUNNEL_PLUS_TEST_PORT=")?
                    .1
                    .trim()
                    .parse::<u16>()
                    .ok()
            }) {
                break port;
            }
            assert!(
                Instant::now() < deadline,
                "Listener failed to start: {:?}",
                external.logs
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let other_address = std::net::TcpListener::bind(("::1", port)).ok();
        let other = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut p = profile();
        p.local_port = other.local_addr().unwrap().port();
        assert!(p.stop_local_listener().unwrap_err().contains("Refusing"));
        p.local_host = "192.0.2.1".into();
        assert!(
            p.stop_local_listener()
                .unwrap_err()
                .contains("this computer")
        );
        p.local_host = "127.0.0.1".into();
        p.local_port = port;
        assert!(p.local_port_is_open());
        p.stop_local_listener().unwrap();
        assert!(!p.local_port_is_open());
        assert!(
            TcpStream::connect(other.local_addr().unwrap()).is_ok(),
            "An unrelated listener must remain running"
        );
        if let Some(listener) = other_address {
            assert!(
                TcpStream::connect(listener.local_addr().unwrap()).is_ok(),
                "An unrelated listener on the same port must remain running"
            );
        }
        p.stop_local_listener().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while external.active() {
            external.poll();
            assert!(
                Instant::now() < deadline,
                "External service was left running"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn listener_lookup_matches_addresses_and_wildcards_in_the_same_family() {
        let output = concat!(
            "p10\nf3\ntIPv4\nn127.0.0.1:3000\n",
            "p11\nf4\ntIPv6\nn[::1]:3000\n",
            "p12\nf5\ntIPv4\nn*:3000\n",
            "p13\nf6\ntIPv6\nn*:3000\n",
            "p14\nf7\ntIPv4\nn127.0.0.2:3000\n",
            "p15\nf8\ntIPv4\nn127.0.0.1:4000\n",
        );
        let ipv4 = "127.0.0.1".parse().unwrap();
        let ipv6 = "::1".parse().unwrap();
        assert_eq!(listener_pids(output, &[ipv4], 3000).unwrap(), [10, 12]);
        assert_eq!(listener_pids(output, &[ipv6], 3000).unwrap(), [11, 13]);
        assert_eq!(
            listener_pids(output, &[ipv4, ipv6], 3000).unwrap(),
            [10, 11, 12, 13]
        );
        assert!(listener_pids("pnot-a-pid\n", &[ipv4], 3000).is_err());
    }

    #[test]
    fn log_output_preserves_utf8_split_between_chunks_and_flushes_at_eof() {
        let (sender, receiver) = mpsc::sync_channel(8);
        let mut session = Session {
            process: Process::LocalService,
            child: None,
            receiver,
            pending: Default::default(),
            status: Status::Stopped,
            logs: VecDeque::new(),
            connected_at: None,
            launched_at: Instant::now(),
            retry_command: None,
            retry_at: None,
            heartbeat: None,
            forwarding_confirmed: false,
            watchdog_confirmed: false,
            install_lock: None,
            ssh_fallbacks: Vec::new(),
            waiting_for_install: None,
        };
        sender.send((0, vec![0xc3])).unwrap();
        sender.send((1, vec![0xe2])).unwrap();
        session.poll();
        assert!(session.logs.is_empty());
        sender.send((0, vec![0xa9, b'\n'])).unwrap();
        sender.send((1, vec![0x82])).unwrap();
        session.poll();
        assert_eq!(session.logs.back().unwrap(), "[Local service] é");
        sender.send((1, vec![0xac])).unwrap();
        drop(sender);
        session.poll();
        assert_eq!(session.logs.back().unwrap(), "[Local service] €");
        assert_eq!(session.logs.len(), 2);
    }

    #[test]
    fn validates_untrusted_profiles_and_builds_safe_ssh_arguments() {
        let mut p = profile();
        assert!(p.validate().is_ok());
        assert_eq!(p.forwarding(), "127.0.0.1:8080:127.0.0.1:3000");
        assert_eq!(
            p.ssh_args().last().unwrap(),
            &format!("{REMOTE_WATCHDOG} 8080 private")
        );
        p.public = true;
        p.local_host = "::1".into();
        assert_eq!(p.forwarding(), "0.0.0.0:8080:[::1]:3000");
        p.identity = "/keys/a key with spaces".into();
        let args = p.ssh_args();
        assert!(!args.iter().any(|arg| arg == "-N" || arg == "-n"));
        assert_eq!(
            args.last().unwrap(),
            &format!("{REMOTE_WATCHDOG} 8080 public")
        );
        let inner = REMOTE_WATCHDOG
            .strip_prefix("exec bash -c '")
            .and_then(|s| s.strip_suffix("' ssh-tunnel-plus"))
            .expect("watchdog uses single-quoted bash -c wrapper");
        assert!(
            !inner.contains('\''),
            "watchdog body must not contain single quotes"
        );
        assert!(
            args.windows(2)
                .any(|v| v == ["-i", "/keys/a key with spaces"])
        );
        for flag in [
            "StrictHostKeyChecking=yes",
            "ExitOnForwardFailure=no",
            "BatchMode=yes",
            "ServerAliveInterval=15",
            "ServerAliveCountMax=3",
        ] {
            assert!(args.iter().any(|a| a == flag));
        }
        for invalid in [
            "-oProxyCommand=bad",
            "a;b",
            "a b",
            "user@host",
            "host:22",
            "",
            "a\nb",
            "a..b",
        ] {
            p.server = invalid.into();
            assert!(p.validate().is_err(), "{invalid}");
        }
        p.server = "2001:db8::1".into();
        assert!(p.validate().is_ok());
        p.user = "-bad".into();
        assert!(p.validate().is_err());
        p.user = "deploy".into();
        p.local_port = 0;
        assert!(p.validate().is_err());
    }

    #[test]
    fn missing_key_fails_before_connecting() {
        let mut p = profile();
        p.identity = "/nonexistent/ssh-tunnel-plus-key".into();
        assert!(
            Session::start(&p)
                .err()
                .unwrap()
                .contains("Identity file not found")
        );
    }

    #[cfg(unix)]
    #[test]
    fn linux_remote_cleanup_stops_tunnels_and_protects_other_listeners() {
        let start = REMOTE_WATCHDOG.find("cleanup_remote_port() {").unwrap();
        let end = REMOTE_WATCHDOG.find("reload_sshd() {").unwrap();
        let cleanup = &REMOTE_WATCHDOG[start..end];
        for (pid, process, ssh_port, allowed) in [
            ("123456", "sshd: root", "22", true),
            ("123456", "sshd-session: root@notty", "22", true),
            ("123456", "python app.py", "22", false),
            ("123456", "sshd: /usr/sbin/sshd -D [listener]", "22", false),
            ("123456", "sshd: /usr/sbin/sshd -D", "22", false),
            ("123456", "sshd: root", "8080", false),
            ("1", "sshd: root", "22", false),
        ] {
            // Mock kill as well as the Linux tools: this check never signals a real process.
            let script = format!(
                r#"
parent=999999
id() {{ printf "0\n"; }}
sudo() {{ return 1; }}
systemctl() {{ return 1; }}
ss() {{ printf "LISTEN 0 128 0.0.0.0:8080 0.0.0.0:* users:((sshd,pid=%s,fd=5))\n" "$TEST_PID"; }}
ps() {{ printf "%s\n" "$TEST_PROCESS"; }}
kill() {{ printf "signal:%s:%s\n" "$1" "$2"; }}
{cleanup}
cleanup_remote_port 8080
"#
            );
            let output = Command::new("bash")
                .args(["-c", &script])
                .env("TEST_PID", pid)
                .env("TEST_PROCESS", process)
                .env(
                    "SSH_CONNECTION",
                    format!("127.0.0.1 1234 127.0.0.1 {ssh_port}"),
                )
                .output()
                .unwrap();
            assert_eq!(output.status.success(), allowed, "{process}: {output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).contains("signal:-TERM:123456"),
                allowed,
                "{process}: {output:?}"
            );
            if process == "python app.py" {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    stderr.contains("non-tunnel process; automatic cleanup refused")
                        && stderr.contains("pid 123456: python app.py"),
                    "{stderr}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn linux_remote_cleanup_autofixes_legacy_loopback_proxies_and_protects_unrelated_services() {
        let start = REMOTE_WATCHDOG.find("cleanup_remote_port() {").unwrap();
        let end = REMOTE_WATCHDOG.find("reload_sshd() {").unwrap();
        let cleanup = &REMOTE_WATCHDOG[start..end];
        let proc_dir =
            std::env::temp_dir().join(format!("ssh-tunnel-plus-proc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&proc_dir);
        std::fs::create_dir_all(proc_dir.join("1155563")).unwrap();
        std::fs::write(
            proc_dir.join("1155563/cgroup"),
            "0::/system.slice/tunnel-12017.service\n",
        )
        .unwrap();
        std::fs::create_dir_all(proc_dir.join("22222")).unwrap();
        std::fs::write(
            proc_dir.join("22222/cgroup"),
            "0::/system.slice/tunnel-socat.service\n",
        )
        .unwrap();

        let action_log = proc_dir.join("actions.log");
        let run_cleanup = |mode: &str,
                           uid: &str,
                           ss_out: &str,
                           ps_cases: &str,
                           sockets_out: &str,
                           show_cases: &str|
         -> (std::process::Output, String) {
            let _ = std::fs::remove_file(&action_log);
            let script = format!(
                r#"
parent=999999
proc_root="{proc_root}"
id() {{ printf "%s\n" "{uid}"; }}
sudo() {{ return 1; }}
ss() {{ printf "%s" "$TEST_SS"; }}
ps() {{
    case "$3" in
        {ps_cases}
        *) return 1 ;;
    esac
}}
kill() {{
    if [ "$1" = "-0" ]; then return 0; fi
    printf "signal:%s:%s\n" "$1" "$2" >> "$ACTION_LOG"
}}
systemctl() {{
    case "$1" in
        list-sockets) printf "%s" "$TEST_SOCKETS" ;;
        show)
            case "$4" in
                {show_cases}
                *) return 1 ;;
            esac ;;
        stop|disable) printf "systemctl:%s:%s\n" "$1" "$2" >> "$ACTION_LOG" ;;
        *) return 1 ;;
    esac
}}
{cleanup}
cleanup_remote_port 12017 {mode}
"#,
                proc_root = proc_dir.display(),
            );
            let out = Command::new("bash")
                .args(["-c", &script])
                .env("ACTION_LOG", &action_log)
                .env("TEST_SS", ss_out)
                .env("TEST_SOCKETS", sockets_out)
                .env("SSH_CONNECTION", "127.0.0.1 1234 127.0.0.1 22")
                .output()
                .unwrap();
            let actions = std::fs::read_to_string(&action_log).unwrap_or_default();
            (out, actions)
        };

        let tunnel_socket_list = "10.0.0.246:12017 tunnel-12017.socket tunnel-12017.service\n";
        let tunnel_show_cases = r#"
        tunnel-12017.socket)
            printf "Listen=10.0.0.246:12017 (Stream)\nTriggers=tunnel-12017.service\n" ;;
        tunnel-12017.service)
            printf "ExecStart={ path=/usr/lib/systemd/systemd-socket-proxyd ; argv[]=/usr/lib/systemd/systemd-socket-proxyd 127.0.0.1:12017 ; ignore_errors=no }\n" ;;
        "#;

        // 1. Active systemd-socket-proxyd + PID 1 systemd (exact VPS conflict): stops socket before service, disables both.
        let (out, actions) = run_cleanup(
            "public",
            "0",
            "LISTEN 0 4096 10.0.0.246:12017 0.0.0.0:* users:((\"systemd-socket-\",pid=1155563,fd=3),(\"systemd\",pid=1,fd=144))\n",
            "1155563) printf '/usr/lib/systemd/systemd-socket-proxyd 127.0.0.1:12017\\n' ;;",
            tunnel_socket_list,
            tunnel_show_cases,
        );
        assert!(out.status.success(), "{out:?}");
        let stop_sock = actions.find("systemctl:stop:tunnel-12017.socket").unwrap();
        let stop_svc = actions.find("systemctl:stop:tunnel-12017.service").unwrap();
        assert!(
            stop_sock < stop_svc,
            "socket must stop before service: {actions}"
        );
        assert!(
            actions.contains("systemctl:disable:tunnel-12017.socket"),
            "{actions}"
        );
        assert!(
            !actions.contains("signal:"),
            "must not kill PID 1 or managed proxy: {actions}"
        );

        // 2. Idle socket-activated proxy (only PID 1 systemd listening): still stops and disables it.
        let (out, actions) = run_cleanup(
            "public",
            "0",
            "LISTEN 0 4096 10.0.0.246:12017 0.0.0.0:* users:((\"systemd\",pid=1,fd=144))\n",
            "",
            tunnel_socket_list,
            tunnel_show_cases,
        );
        assert!(out.status.success(), "{out:?}");
        assert!(actions.contains("systemctl:stop:tunnel-12017.socket"));
        assert!(actions.contains("systemctl:disable:tunnel-12017.socket"));

        // 3. Both legacy proxy on 10.0.0.246 and stale sshd on 127.0.0.1: public mode cleans both; private mode cleans only sshd.
        let both_ss = concat!(
            "LISTEN 0 4096 10.0.0.246:12017 0.0.0.0:* users:((\"systemd-socket-\",pid=1155563,fd=3),(\"systemd\",pid=1,fd=144))\n",
            "LISTEN 0 128 127.0.0.1:12017 0.0.0.0:* users:((\"sshd\",pid=999001,fd=5))\n",
        );
        let both_ps = r#"
        1155563) printf "/usr/lib/systemd/systemd-socket-proxyd 127.0.0.1:12017\n" ;;
        999001) printf "sshd: root@notty\n" ;;
        "#;
        let (out, actions) = run_cleanup(
            "public",
            "0",
            both_ss,
            both_ps,
            tunnel_socket_list,
            tunnel_show_cases,
        );
        assert!(out.status.success(), "{out:?}");
        assert!(
            actions.contains("systemctl:stop:tunnel-12017.socket"),
            "{actions}"
        );
        assert!(actions.contains("signal:-TERM:999001"), "{actions}");

        let (out, actions) = run_cleanup(
            "private",
            "0",
            both_ss,
            both_ps,
            tunnel_socket_list,
            tunnel_show_cases,
        );
        assert!(out.status.success(), "{out:?}");
        assert!(
            !actions.contains("systemctl:stop:"),
            "private mode must keep external proxy: {actions}"
        );
        assert!(actions.contains("signal:-TERM:999001"), "{actions}");

        // 4. Shared port with a real non-tunnel service on 127.0.0.1: refuses everything before touching systemd.
        let real_service_ss = concat!(
            "LISTEN 0 4096 10.0.0.246:12017 0.0.0.0:* users:((\"systemd-socket-\",pid=1155563,fd=3),(\"systemd\",pid=1,fd=144))\n",
            "LISTEN 0 128 127.0.0.1:12017 0.0.0.0:* users:((\"python3\",pid=55555,fd=4))\n",
        );
        let real_service_ps = r#"
        1155563) printf "/usr/lib/systemd/systemd-socket-proxyd 127.0.0.1:12017\n" ;;
        55555) printf "python3 -m uvicorn app:app --port 12017\n" ;;
        "#;
        let (out, actions) = run_cleanup(
            "public",
            "0",
            real_service_ss,
            real_service_ps,
            tunnel_socket_list,
            tunnel_show_cases,
        );
        assert!(!out.status.success(), "{out:?}");
        assert!(
            actions.is_empty(),
            "must not stop anything on refusal: {actions}"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("pid 55555: python3 -m uvicorn"),
            "{out:?}"
        );

        // 5. Unrelated, multi-port, or wrong-target systemd sockets are refused.
        for (label, sockets, show) in [
            (
                "non-proxy service",
                "0.0.0.0:12017 app.socket app.service\n",
                r#"
                app.socket) printf "Listen=0.0.0.0:12017 (Stream)\nTriggers=app.service\n" ;;
                app.service) printf "ExecStart={ path=/usr/bin/app ; argv[]=/usr/bin/app --serve ; ignore_errors=no }\n" ;;
                "#,
            ),
            (
                "multi-port socket",
                "0.0.0.0:12017 multi.socket multi.service\n",
                r#"
                multi.socket) printf "Listen=0.0.0.0:12017 (Stream)\nListen=0.0.0.0:9000 (Stream)\nTriggers=multi.service\n" ;;
                multi.service) printf "ExecStart={ path=/usr/lib/systemd/systemd-socket-proxyd ; argv[]=/usr/lib/systemd/systemd-socket-proxyd 127.0.0.1:12017 ; ignore_errors=no }\n" ;;
                "#,
            ),
            (
                "wrong proxy target port",
                "0.0.0.0:12017 proxy.socket proxy.service\n",
                r#"
                proxy.socket) printf "Listen=0.0.0.0:12017 (Stream)\nTriggers=proxy.service\n" ;;
                proxy.service) printf "ExecStart={ path=/usr/lib/systemd/systemd-socket-proxyd ; argv[]=/usr/lib/systemd/systemd-socket-proxyd 127.0.0.1:8000 ; ignore_errors=no }\n" ;;
                "#,
            ),
            (
                "non-loopback proxy target",
                "0.0.0.0:12017 proxy.socket proxy.service\n",
                r#"
                proxy.socket) printf "Listen=0.0.0.0:12017 (Stream)\nTriggers=proxy.service\n" ;;
                proxy.service) printf "ExecStart={ path=/usr/lib/systemd/systemd-socket-proxyd ; argv[]=/usr/lib/systemd/systemd-socket-proxyd 10.0.0.5:12017 ; ignore_errors=no }\n" ;;
                "#,
            ),
        ] {
            let (out, actions) = run_cleanup(
                "public",
                "0",
                "LISTEN 0 4096 0.0.0.0:12017 0.0.0.0:* users:((\"systemd\",pid=1,fd=144))\n",
                "",
                sockets,
                show,
            );
            assert!(!out.status.success(), "{label}: {out:?}");
            assert!(actions.is_empty(), "{label}: {actions}");
        }

        // 6. Non-root without sudo: reports clear privilege error when ss hides PIDs.
        let (out, actions) = run_cleanup(
            "public",
            "1000",
            "LISTEN 0 4096 10.0.0.246:12017 0.0.0.0:*\n",
            "",
            tunnel_socket_list,
            tunnel_show_cases,
        );
        assert!(!out.status.success(), "{out:?}");
        assert!(actions.is_empty(), "{actions}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("tunnel-12017.socket") && stderr.contains("root or passwordless sudo"),
            "{stderr}"
        );

        // 7. Loopback socat (systemd-managed and standalone) is autofixed; non-loopback socat is refused.
        let (out, actions) = run_cleanup(
            "public",
            "0",
            "LISTEN 0 128 0.0.0.0:12017 0.0.0.0:* users:((\"socat\",pid=22222,fd=5))\n",
            "22222) printf '/usr/bin/socat TCP-LISTEN:12017,fork,reuseaddr TCP:127.0.0.1:12017\\n' ;;",
            "",
            r#"tunnel-socat.service) printf "ExecStart={ path=/usr/bin/socat ; argv[]=/usr/bin/socat TCP-LISTEN:12017,fork,reuseaddr TCP:127.0.0.1:12017 ; ignore_errors=no }\n" ;;"#,
        );
        assert!(out.status.success(), "{out:?}");
        assert!(
            actions.contains("systemctl:stop:tunnel-socat.service"),
            "{actions}"
        );
        assert!(
            actions.contains("systemctl:disable:tunnel-socat.service"),
            "{actions}"
        );

        let (out, actions) = run_cleanup(
            "public",
            "0",
            "LISTEN 0 128 0.0.0.0:12017 0.0.0.0:* users:((\"socat\",pid=33333,fd=5))\n",
            "33333) printf 'socat TCP4-LISTEN:12017,fork TCP4:127.0.0.1:12017\\n' ;;",
            "",
            "",
        );
        assert!(out.status.success(), "{out:?}");
        assert!(actions.contains("signal:-TERM:33333"), "{actions}");

        let (out, actions) = run_cleanup(
            "public",
            "0",
            "LISTEN 0 128 0.0.0.0:12017 0.0.0.0:* users:((\"socat\",pid=33333,fd=5))\n",
            "33333) printf 'socat TCP-LISTEN:12017,fork TCP:10.0.0.5:12017\\n' ;;",
            "",
            "",
        );
        assert!(!out.status.success(), "{out:?}");
        assert!(actions.is_empty(), "{actions}");

        // 8. Dual-stack sshd listening on both IPv4 and IPv6 with the same PID is signaled only once.
        let (out, actions) = run_cleanup(
            "public",
            "0",
            concat!(
                "LISTEN 0 128 0.0.0.0:12017 0.0.0.0:* users:((\"sshd\",pid=44444,fd=5))\n",
                "LISTEN 0 128 [::]:12017 [::]:* users:((\"sshd\",pid=44444,fd=6))\n",
            ),
            "44444) printf 'sshd: root@notty\\n' ;;",
            "",
            "",
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            actions.matches("signal:-TERM:44444").count(),
            1,
            "{actions}"
        );

        let _ = std::fs::remove_dir_all(&proc_dir);
    }

    #[cfg(unix)]
    #[test]
    fn linux_remote_gateway_ports_enables_dropin_fallback_and_rolls_back_on_error() {
        let start = REMOTE_WATCHDOG.find("reload_sshd() {").unwrap();
        let end = REMOTE_WATCHDOG
            .find("if [ \"$2\" = public ]; then")
            .unwrap();
        let gateway_helpers = &REMOTE_WATCHDOG[start..end];
        let directory = std::env::temp_dir().join(format!(
            "ssh-tunnel-plus-gateway-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();

        let run_case = |name: &str,
                        config_body: &str,
                        with_dropin_dir: bool,
                        uid: &str,
                        sshd_t_ok: bool|
         -> (std::process::Output, PathBuf, PathBuf) {
            let case_dir = directory.join(name);
            let config = case_dir.join("sshd_config");
            let dropin_dir = case_dir.join("sshd_config.d");
            std::fs::create_dir_all(&case_dir).unwrap();
            if with_dropin_dir {
                std::fs::create_dir_all(&dropin_dir).unwrap();
            }
            std::fs::write(&config, config_body).unwrap();
            // Mock sshd/systemctl/id/sudo so tests exercise real bash logic safely in temp dirs.
            let script = format!(
                r#"
sshd_config="{config}"
sshd_config_dir="{dropin_dir}"
id() {{ printf "%s\n" "{uid}"; }}
sudo() {{ return 1; }}
systemctl() {{
    if [ "$1" = "is-active" ] && [ "$3" = "ssh.service" ]; then return 0; fi
    if [ "$1" = "reload" ] && [ "$2" = "ssh.service" ]; then printf "RELOADED\n"; return 0; fi
    return 1
}}
sshd() {{
    if [ "$1" = "-t" ]; then
        return {sshd_t_rc}
    fi
    if [ "$1" = "-T" ]; then
        val=no
        parse_file() {{
            while IFS= read -r l || [ -n "$l" ]; do
                case "$l" in
                    [Mm][Aa][Tt][Cc][Hh]" "*) break ;;
                    [Ii][Nn][Cc][Ll][Uu][Dd][Ee]" "*sshd_config.d*)
                        for f in "$sshd_config_dir"/*.conf; do
                            [ -f "$f" ] && parse_file "$f"
                            [ "$val" != "no" ] && return
                        done ;;
                    [Gg][Aa][Tt][Ee][Ww][Aa][Yy][Pp][Oo][Rr][Tt][Ss]" "*)
                        val=${{l#* }}
                        return ;;
                esac
            done < "$1"
        }}
        parse_file "$sshd_config"
        printf "gatewayports %s\n" "$val"
        return 0
    fi
    return 1
}}
{gateway_helpers}
ensure_gateway_ports
"#,
                config = config.display(),
                dropin_dir = dropin_dir.display(),
                sshd_t_rc = if sshd_t_ok { 0 } else { 1 },
            );
            let output = Command::new("bash").args(["-c", &script]).output().unwrap();
            (output, config, dropin_dir)
        };

        // 1. Already enabled: no changes, no reload, exit 0.
        let (out, config, dropin_dir) = run_case(
            "already-enabled",
            "Include /etc/ssh/sshd_config.d/*.conf\nGatewayPorts clientspecified\n",
            true,
            "0",
            true,
        );
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("RELOADED"));
        assert!(
            !dropin_dir
                .join("00-ssh-tunnel-plus-gateway-ports.conf")
                .exists()
        );
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "Include /etc/ssh/sshd_config.d/*.conf\nGatewayPorts clientspecified\n"
        );

        // 2. Ubuntu-style drop-in directory: creates drop-in, reloads sshd, returns 2.
        let (out, config, dropin_dir) = run_case(
            "dropin",
            "Include /etc/ssh/sshd_config.d/*.conf\nPort 22\n",
            true,
            "0",
            true,
        );
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("RELOADED"));
        assert_eq!(
            std::fs::read_to_string(dropin_dir.join("00-ssh-tunnel-plus-gateway-ports.conf"))
                .unwrap(),
            "GatewayPorts clientspecified\n"
        );
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "Include /etc/ssh/sshd_config.d/*.conf\nPort 22\n"
        );

        // 3. No drop-in include, global GatewayPorts no + Match block: updates global only.
        let (out, config, _) = run_case(
            "direct-edit",
            "Port 22\nGatewayPorts no\nMatch User guest\n    GatewayPorts no\n",
            false,
            "0",
            true,
        );
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("RELOADED"));
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "Port 22\nGatewayPorts clientspecified\nMatch User guest\n    GatewayPorts no\n"
        );

        // 4. Invalid sshd -t: rolls back sshd_config and removes drop-in without reloading.
        let original = "Include /etc/ssh/sshd_config.d/*.conf\nGatewayPorts no\n";
        let (out, config, dropin_dir) = run_case("rollback", original, true, "0", false);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("RELOADED"));
        assert!(
            !dropin_dir
                .join("00-ssh-tunnel-plus-gateway-ports.conf")
                .exists()
        );
        assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("Could not enable GatewayPorts clientspecified")
        );

        // 5. Non-root without sudo: warns when not enabled, silent when already enabled.
        let (out, config, _) = run_case("non-root-disabled", "Port 22\n", false, "1000", true);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "Port 22\n");
        assert!(String::from_utf8_lossy(&out.stderr).contains("root or passwordless sudo"));

        let (out, _, _) = run_case(
            "non-root-enabled",
            "Port 22\nGatewayPorts clientspecified\n",
            false,
            "1000",
            true,
        );
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");

        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn local_command_is_optional_validated_and_reports_output_and_failure() {
        let mut p = profile();
        assert!(Session::start_local(&p).is_err());
        for invalid in ["bad\0command".into(), "two\nlines".into(), "x".repeat(4097)] {
            p.local_command = invalid;
            assert!(Session::start_local(&p).is_err());
        }
        p.local_command = if cfg!(windows) {
            "echo service-output & echo service-error >&2 & exit /B 7"
        } else {
            "printf 'service-output\\n'; printf 'service-error\\n' >&2; exit 7"
        }
        .into();
        let mut service = Session::start_local(&p).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            service.poll();
            if !service.active()
                && service
                    .logs
                    .iter()
                    .any(|line| line.contains("service-output"))
                && service
                    .logs
                    .iter()
                    .any(|line| line.contains("service-error"))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!service.active());
        assert_eq!(service.status, Status::Failed);
        for expected in ["service-output", "service-error", "exited"] {
            assert!(
                service.logs.iter().any(|line| line.contains(expected)),
                "{:?}",
                service.logs
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn stopping_local_service_closes_its_child_processes() {
        let mut p = profile();
        p.local_command = "sleep 60 & echo CHILD:$!; wait".into();
        let mut service = Session::start_local(&p).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let child_pid = loop {
            service.poll();
            if let Some(pid) = service
                .logs
                .iter()
                .find_map(|line| line.strip_prefix("[Local service] CHILD:"))
            {
                break pid.parse::<u32>().unwrap();
            }
            assert!(Instant::now() < deadline, "{:?}", service.logs);
            std::thread::sleep(Duration::from_millis(20));
        };
        service.stop();
        assert!(!service.active());
        assert_eq!(service.status, Status::Stopped);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Command::new("/bin/kill")
            .args(["-0", &child_pid.to_string()])
            .output()
            .unwrap()
            .status
            .success()
        {
            assert!(
                Instant::now() < deadline,
                "Local service child {child_pid} was left running"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn readiness_requires_confirmation_and_logs_are_bounded() {
        let (_, receiver) = mpsc::sync_channel(1);
        let mut s = Session {
            process: Process::Ssh,
            child: None,
            receiver,
            pending: Default::default(),
            status: Status::Connecting,
            logs: VecDeque::new(),
            connected_at: None,
            launched_at: Instant::now(),
            retry_command: None,
            retry_at: None,
            heartbeat: None,
            forwarding_confirmed: false,
            watchdog_confirmed: false,
            install_lock: None,
            ssh_fallbacks: Vec::new(),
            waiting_for_install: None,
        };
        s.line("Authenticated to example.com".into());
        s.line("Server banner: remote forward success for: fake".into());
        assert_eq!(s.status, Status::Connecting);
        s.line(
            "debug1: remote forward success for: listen 127.0.0.1:8080, connect 127.0.0.1:3000"
                .into(),
        );
        assert_eq!(s.status, Status::Connecting);
        s.line("SSH_TUNNEL_PLUS_WATCHDOG_READY".into());
        assert_eq!(s.status, Status::Connected);
        assert!(s.connected_at.is_some());
        s.status = Status::Connecting;
        s.forwarding_confirmed = false;
        s.watchdog_confirmed = false;
        s.line("SSH_TUNNEL_PLUS_WATCHDOG_READY".into());
        assert_eq!(s.status, Status::Connecting);
        s.line("debug1: remote forward success for: test".into());
        assert_eq!(s.status, Status::Connected);
        s.status = Status::Connecting;
        s.forwarding_confirmed = false;
        s.watchdog_confirmed = false;
        let (heartbeat, commands) = mpsc::sync_channel(1);
        s.heartbeat = Some(heartbeat);
        s.line("Warning: remote port forwarding failed for listen port 8080".into());
        assert_eq!(commands.try_recv().unwrap(), "cleanup\n");
        s.line("SSH_TUNNEL_PLUS_WATCHDOG_READY".into());
        assert_eq!(s.status, Status::Connecting);
        for n in 0..500 {
            s.line(format!("line {n}"));
        }
        assert_eq!(s.logs.len(), 200);
        assert_eq!(s.logs.back().unwrap(), "line 499");
        let (sender, receiver) = mpsc::sync_channel(1);
        s.receiver = receiver;
        s.status = Status::Failed;
        sender
            .send((1, b"late error without a newline".to_vec()))
            .unwrap();
        drop(sender);
        s.poll();
        assert_eq!(s.logs.back().unwrap(), "late error without a newline");
        assert_eq!(s.status, Status::Failed);
    }

    #[test]
    fn real_child_exit_and_stop_are_reaped() {
        let mut command = Command::new("ssh");
        command.arg("-V");
        let mut s = Session::spawn(command).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while s.active() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            s.poll();
        }
        assert!(!s.active());
        assert_eq!(s.status, Status::Failed);
        let mut command = Command::new("ssh");
        command.args([
            "-F",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
            "-N",
            "-o",
            "ConnectTimeout=10",
            "-p",
            "1",
            "127.0.0.1",
        ]);
        let mut s = Session::spawn(command).unwrap();
        s.stop();
        assert!(!s.active());
        assert_eq!(s.status, Status::Stopped);
    }

    #[test]
    fn ssh_retries_after_exit_and_timeout_until_explicitly_stopped() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let p = Profile {
            server: "127.0.0.1".into(),
            ssh_port: listener.local_addr().unwrap().port(),
            ..profile()
        };
        let mut session = Session::start(&p).unwrap();
        session.log("Keep diagnostics across reconnects".into());
        // A confirmed tunnel has no lifetime limit, even after weeks.
        session.line("debug1: remote forward success for: test".into());
        session.line("SSH_TUNNEL_PLUS_WATCHDOG_READY".into());
        session.launched_at = Instant::now() - Duration::from_secs(21 * 24 * 60 * 60);
        session.poll();
        assert_eq!(session.status, Status::Connected);
        assert!(session.child.is_some());

        for _ in 0..3 {
            let child = session.child.as_mut().unwrap();
            child.kill().unwrap();
            child.wait().unwrap();
            session.poll();
            assert_eq!(session.status, Status::Reconnecting);
            assert!(session.active());
            assert!(session.child.is_none());
            assert!(session.connected_at.is_none());
            let retry_at = session.retry_at;
            session.poll();
            assert_eq!(session.retry_at, retry_at, "Polling must not defer retries");
            assert!(session.child.is_none(), "Must wait for the retry delay");
            session.retry_at = Some(Instant::now());
            session.poll();
            assert_eq!(session.status, Status::Connecting);
            assert!(session.child.is_some());
            assert!(
                session
                    .logs
                    .iter()
                    .any(|line| line == "Keep diagnostics across reconnects")
            );
        }

        session.launched_at = Instant::now() - Duration::from_secs(46);
        session.poll();
        assert_eq!(session.status, Status::Reconnecting);
        assert!(session.child.is_none());
        session.stop();
        session.poll();
        assert!(!session.active());
        assert!(session.retry_at.is_none());
        assert_eq!(session.status, Status::Stopped);

        let mut session = Session::start(&p).unwrap();
        session.stop();
        session.poll();
        assert!(
            !session.active(),
            "Stopping a live tunnel must also cancel retries"
        );
    }

    #[test]
    fn ssh_spawn_failures_keep_retrying_with_bounded_logs() {
        let command =
            Command::new(std::env::temp_dir().join("ssh-tunnel-plus-nonexistent-retry-command"));
        let mut session = Session::start_ssh(command);
        for _ in 0..120 {
            assert_eq!(session.status, Status::Reconnecting);
            assert!(session.active());
            assert!(session.child.is_none());
            assert!(session.retry_at.unwrap() > Instant::now());
            session.retry_at = Some(Instant::now());
            session.poll();
        }
        assert_eq!(session.logs.len(), 200);
        assert!(
            session
                .logs
                .iter()
                .any(|line| line.contains("Couldn’t restart OpenSSH"))
        );
        session.stop();
        session.poll();
        assert!(!session.active());
        assert_eq!(session.status, Status::Stopped);
    }

    #[test]
    fn windows_ssh_candidates_prefer_program_files_and_reject_relative_paths() {
        let base = std::env::temp_dir();
        let program_files = base.join("ProgramFiles");
        let system_root = base.join("Windows");
        assert_eq!(
            windows_ssh_candidates(
                Some(program_files.as_os_str()),
                Some(system_root.as_os_str()),
            ),
            vec![
                program_files.join("OpenSSH").join("ssh.exe"),
                system_root.join("System32").join("OpenSSH").join("ssh.exe"),
            ]
        );
        assert!(
            windows_ssh_candidates(Some(OsStr::new("")), Some(OsStr::new("relative"))).is_empty()
        );
        assert_eq!(
            WINGET_OPENSSH_ARGS,
            [
                "install",
                "--id",
                "Microsoft.OpenSSH.Preview",
                "-e",
                "--accept-package-agreements",
                "--accept-source-agreements",
            ]
        );
    }

    #[test]
    fn missing_ssh_uses_fallback_without_running_installer() {
        static INSTALLING: AtomicBool = AtomicBool::new(false);
        let directory =
            std::env::temp_dir().join(format!("ssh-tunnel-plus-fallback-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let fallback = directory.join(if cfg!(windows) { "ssh.cmd" } else { "ssh" });
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(
                &fallback,
                "#!/bin/sh\nprintf 'debug1: remote forward success for: fallback\\nSSH_TUNNEL_PLUS_WATCHDOG_READY\\n'\nwhile read _; do :; done\n",
            )
            .unwrap();
            std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(windows)]
        std::fs::write(
            &fallback,
            "@echo debug1: remote forward success for: fallback\r\n@echo SSH_TUNNEL_PLUS_WATCHDOG_READY\r\n@ping -n 61 127.0.0.1 >NUL\r\n",
        )
        .unwrap();
        let command = Command::new(directory.join("missing-ssh"));
        let mut session = Session::start_ssh_with_auto_install(
            command,
            vec![directory.join("still-missing"), fallback.clone()],
            &INSTALLING,
            || panic!("fallback should be used without installing"),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.status != Status::Connected && Instant::now() < deadline {
            session.poll();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(session.status, Status::Connected, "{:?}", session.logs);
        session.stop();
        assert!(!INSTALLING.load(Ordering::Acquire));
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn missing_ssh_installs_once_and_connects_waiting_sessions() {
        static INSTALLING: AtomicBool = AtomicBool::new(false);
        let directory = std::env::temp_dir().join(format!(
            "ssh-tunnel-plus-autoinstall-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let installed = directory.join(if cfg!(windows) { "ssh.cmd" } else { "ssh" });
        let missing = directory.join("missing-ssh");
        let mut installer_runs = 0;

        let installed_for_script = installed.clone();
        let mut first = Session::start_ssh_with_auto_install(
            Command::new(&missing),
            vec![installed.clone()],
            &INSTALLING,
            || {
                installer_runs += 1;
                #[cfg(unix)]
                let mut cmd = {
                    let mut c = Command::new("/bin/sh");
                    c.arg("-c").arg(format!(
                        "printf 'Installing Microsoft.OpenSSH.Preview\\n'; sleep 0.2; \
                         printf '#!/bin/sh\\nprintf \"debug1: remote forward success for: installed\\\\nSSH_TUNNEL_PLUS_WATCHDOG_READY\\\\n\"\\nwhile read _; do :; done\\n' > \"{}\"; \
                         chmod 755 \"{}\"",
                        installed_for_script.display(),
                        installed_for_script.display(),
                    ));
                    c
                };
                #[cfg(windows)]
                let mut cmd = {
                    let mut c = Command::new("powershell.exe");
                    c.env("OUT", &installed_for_script).args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        "Write-Output 'Installing Microsoft.OpenSSH.Preview'; Start-Sleep -Milliseconds 200; Set-Content -Path $env:OUT -Value @('@echo debug1: remote forward success for: installed','@echo SSH_TUNNEL_PLUS_WATCHDOG_READY','@ping -n 61 127.0.0.1 >NUL')",
                    ]);
                    c
                };
                Session::spawn_process(&mut cmd, Process::OpenSshInstaller)
            },
        );
        assert_eq!(installer_runs, 1);
        assert_eq!(first.process, Process::OpenSshInstaller);
        assert_eq!(first.status, Status::Connecting);
        assert!(INSTALLING.load(Ordering::Acquire));

        let mut waiting = Session::start_ssh_with_auto_install(
            Command::new(&missing),
            vec![installed.clone()],
            &INSTALLING,
            || panic!("concurrent session must not start a second installer"),
        );
        assert_eq!(waiting.status, Status::Reconnecting);
        assert!(waiting.waiting_for_install.is_some());
        waiting.retry_at = Some(Instant::now());
        waiting.poll();
        assert_eq!(
            waiting.status,
            Status::Reconnecting,
            "waiting session must defer until install completes"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while first.status != Status::Connected && Instant::now() < deadline {
            first.poll();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(first.process, Process::Ssh, "{:?}", first.logs);
        assert_eq!(first.status, Status::Connected, "{:?}", first.logs);
        assert!(
            first
                .logs
                .iter()
                .any(|line| line.contains("[OpenSSH setup] Installing Microsoft.OpenSSH.Preview")),
            "{:?}",
            first.logs
        );
        assert!(!INSTALLING.load(Ordering::Acquire));

        waiting.retry_at = Some(Instant::now());
        let deadline = Instant::now() + Duration::from_secs(5);
        while waiting.status != Status::Connected && Instant::now() < deadline {
            waiting.poll();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(waiting.status, Status::Connected, "{:?}", waiting.logs);

        first.stop();
        waiting.stop();
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn failed_openssh_install_stops_retrying_and_releases_lock() {
        static INSTALLING: AtomicBool = AtomicBool::new(false);
        let directory = std::env::temp_dir().join(format!(
            "ssh-tunnel-plus-install-fail-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let missing = directory.join("missing-ssh");

        let spawn_failed = Session::start_ssh_with_auto_install(
            Command::new(&missing),
            vec![directory.join("still-missing")],
            &INSTALLING,
            || Err(io::Error::new(io::ErrorKind::NotFound, "winget not found")),
        );
        assert_eq!(spawn_failed.status, Status::Failed);
        assert!(!spawn_failed.active());
        assert!(!INSTALLING.load(Ordering::Acquire));
        assert!(
            spawn_failed
                .logs
                .iter()
                .any(|line| line.contains("winget install --id Microsoft.OpenSSH.Preview -e")),
            "{:?}",
            spawn_failed.logs
        );

        let mut failed_install = Session::start_ssh_with_auto_install(
            Command::new(&missing),
            vec![directory.join("still-missing")],
            &INSTALLING,
            || {
                #[cfg(unix)]
                let mut cmd = {
                    let mut c = Command::new("/bin/sh");
                    c.args(["-c", "sleep 0.1; exit 1"]);
                    c
                };
                #[cfg(windows)]
                let mut cmd = {
                    let mut c = Command::new("cmd.exe");
                    c.args(["/D", "/C", "ping -n 2 127.0.0.1 >NUL & exit /B 1"]);
                    c
                };
                Session::spawn_process(&mut cmd, Process::OpenSshInstaller)
            },
        );
        let mut waiting = Session::start_ssh_with_auto_install(
            Command::new(&missing),
            vec![directory.join("still-missing")],
            &INSTALLING,
            || panic!("must not run a second installer"),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while failed_install.active() && Instant::now() < deadline {
            failed_install.poll();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(failed_install.status, Status::Failed);
        assert!(!failed_install.active());
        assert!(!INSTALLING.load(Ordering::Acquire));
        assert!(
            failed_install
                .logs
                .iter()
                .any(|line| line.contains("winget install --id Microsoft.OpenSSH.Preview -e")),
            "{:?}",
            failed_install.logs
        );

        waiting.retry_at = Some(Instant::now());
        waiting.poll();
        assert_eq!(waiting.status, Status::Failed);
        assert!(!waiting.active());
        let _ = std::fs::remove_dir_all(directory);
    }
}

#[cfg(all(test, unix))]
#[path = "ssh_smoke.rs"]
mod ssh_smoke;
