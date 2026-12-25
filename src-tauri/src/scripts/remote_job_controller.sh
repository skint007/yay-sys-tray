# shellcheck shell=bash
# Starts, attaches to, or watches one remote update. Runs over SSH through
# `bash -c`, with remote_job.rs putting the exit codes and the marker in front,
# so each of them is defined in exactly one place.
# shellcheck disable=SC2154
set -u

job_id=$1
command_b64=$2
runner_b64=$3
restart=$4
restart_delay=$5
mode=$6
umask 077
case "$job_id" in
    *[!0-9-]*|'') echo "Invalid remote update job id." >&2; exit 2 ;;
esac
case "$mode" in
    attach|status) ;;
    *) echo "Invalid remote update mode." >&2; exit 2 ;;
esac
session="yay-sys-tray-$job_id"
job_dir=${XDG_STATE_HOME:-"$HOME/.local/state"}/yay-sys-tray/remote-update
result_file="$job_dir/results/$job_id"
output_file="$job_dir/output-$job_id.log"

mkdir -p "$job_dir/results"
chmod 700 "$job_dir" "$job_dir/results"
exec 9> "$job_dir/lock"
flock 9

read_state() {
    state=
    value=
    if [ -f "$job_dir/state" ]; then
        read -r state value < "$job_dir/state" || true
    fi
}

write_state() {
    printf '%s\n' "$1" > "$job_dir/state.next" && mv "$job_dir/state.next" "$job_dir/state"
}

write_result() {
    id=$1
    result=$2
    [ -n "$id" ] || return
    printf '%s\n' "$result" > "$job_dir/results/$id.next" \
        && mv "$job_dir/results/$id.next" "$job_dir/results/$id"
}

current=
if [ -f "$job_dir/current" ]; then
    read -r current < "$job_dir/current" || true
fi
case "$current" in
    *[!0-9-]*) current= ;;
esac
current_session="yay-sys-tray-$current"
read_state

pending=
if [ -f "$job_dir/pending" ]; then
    read -r pending < "$job_dir/pending" || true
fi

# The request files are durable before `pending` is written. If the SSH shell
# dies while publishing `current`, the next visible watcher can finish that
# small transaction without rebuilding or rerunning anything.
if [ "$current" != "$job_id" ] && [ "$pending" = "$job_id" ]; then
    if [ "$mode" = status ]; then
        flock -u 9
        exit "$JOB_NOT_STARTED"
    else
        write_state starting
        printf '%s\n' "$job_id" > "$job_dir/current"
        rm -f "$job_dir/pending"
        current=$job_id
        current_session=$session
        state=starting
    fi
fi

# A request id is never reusable. If a late watcher returns after newer jobs
# have run, its own result ends that watcher instead of rerunning its command.
if [ "$current" != "$job_id" ] && [ -f "$result_file" ]; then
    requested_state=
    requested_value=
    read -r requested_state requested_value < "$result_file" || true
    flock -u 9
    if [ "$requested_state" = 'done' ]; then
        if [ "$mode" = attach ] && [ -s "$output_file" ]; then
            cat "$output_file"
        fi
        [ "$requested_value" -eq 0 ] && exit 0
        echo "Remote update failed with exit status $requested_value." >&2
        exit 1
    fi
    echo "This remote update request is no longer active." >&2
    exit 1
fi

# The tray's background monitor may arrive before the visible terminal. It is
# observation-only and must never create a job that could wait for input with
# no terminal attached.
if [ "$mode" = status ] && { [ "$current" != "$job_id" ] || [ -z "$state" ]; }; then
    if ! command -v tmux >/dev/null 2>&1; then
        echo "tmux is required on the remote host for reconnectable updates." >&2
        flock -u 9
        exit "$JOB_NO_TMUX"
    fi
    flock -u 9
    exit "$JOB_NOT_STARTED"
fi

# Reconcile the old job before deciding whether this request may replace it.
if [ "$state" = rebooting ]; then
    boot_id=$(cat /proc/sys/kernel/random/boot_id)
    if [ "$boot_id" != "$value" ]; then
        write_state 'done 0'
        write_result "$current" 'done 0'
        state='done'
        value=0
    fi
elif [ "$state" = running ] && ! tmux has-session -t "$current_session" 2>/dev/null; then
    write_state 'done 125'
    write_result "$current" 'done 125'
    state='done'
    value=125
elif [ "$state" = starting ] && [ "$current" != "$job_id" ] \
    && ! tmux has-session -t "$current_session" 2>/dev/null; then
    write_state 'done 125'
    write_result "$current" 'done 125'
    state='done'
    value=125
fi

# A disconnect can kill this controller after it records the request id but
# before it records `starting`. The same request may safely finish that start.
if [ "$current" = "$job_id" ] && [ -z "$state" ]; then
    printf '%s' "$command_b64" > "$job_dir/command.b64"
    printf '%s' "$runner_b64" | base64 -d > "$job_dir/runner.sh"
    printf '%s\n' "$restart" > "$job_dir/restart"
    printf '%s\n' "$restart_delay" > "$job_dir/restart-delay"
    : > "$output_file"
    chmod 700 "$job_dir/runner.sh"
    write_state starting
    write_result "$job_id" starting
    state=starting
fi

if [ -n "$current" ] && [ "$current" != "$job_id" ] \
    && { [ "$state" = starting ] || [ "$state" = running ] || [ "$state" = rebooting ]; }; then
    echo "Another yay-sys-tray update is already running on this host."
    flock -u 9
    exit "$JOB_BUSY"
fi

# The package command is done, but its pane may still be flushing the final
# output into its log. Wait for that short cleanup instead of truncating the
# log for a new request underneath it.
if [ -n "$current" ] && [ "$current" != "$job_id" ] && [ "$state" = 'done' ] \
    && tmux has-session -t "$current_session" 2>/dev/null; then
    echo "The previous remote update is finishing."
    flock -u 9
    exit "$JOB_RETRY"
fi

if [ "$current" != "$job_id" ]; then
    if ! command -v tmux >/dev/null 2>&1; then
        echo "tmux is required on the remote host for reconnectable updates." >&2
        flock -u 9
        exit "$JOB_NO_TMUX"
    fi

    if [ -n "$current" ]; then
        rm -f "$job_dir/output-$current.log"
    fi
    printf '%s' "$command_b64" > "$job_dir/command.b64"
    printf '%s' "$runner_b64" | base64 -d > "$job_dir/runner.sh"
    printf '%s\n' "$restart" > "$job_dir/restart"
    printf '%s\n' "$restart_delay" > "$job_dir/restart-delay"
    : > "$output_file"
    chmod 700 "$job_dir/runner.sh"
    printf '%s\n' "$job_id" > "$job_dir/pending.next"
    mv "$job_dir/pending.next" "$job_dir/pending"
    write_result "$job_id" starting
    write_state starting
    printf '%s\n' "$job_id" > "$job_dir/current"
    rm -f "$job_dir/pending"
    current=$job_id
    state=starting
fi

if [ "$state" = starting ] && [ "$mode" = attach ]; then
    if ! tmux has-session -t "$session" 2>/dev/null; then
        if ! tmux new-session -d -s "$session" "$job_dir/runner.sh"; then
            write_state 'done 125'
            write_result "$job_id" 'done 125'
            flock -u 9
            echo "Could not start the remote tmux session." >&2
            exit 1
        fi
    fi
    read_state
fi

if [ "$state" = rebooting ] && ! tmux has-session -t "$session" 2>/dev/null; then
    echo "The update finished. Waiting for the host to reboot..."
    flock -u 9
    exit "$JOB_RETRY"
fi

if [ "$state" = 'done' ]; then
    flock -u 9
    if [ "$mode" = attach ] && [ -s "$output_file" ]; then
        cat "$output_file"
    fi
    if [ "$value" -eq 0 ]; then
        exit 0
    fi
    echo "Remote update failed with exit status $value." >&2
    exit 1
fi

if [ "$mode" = status ]; then
    flock -u 9
    printf '%s\n' "$JOB_OBSERVED"
    starting_checks=0
    while true; do
        flock 9
        observed_current=
        if [ -f "$job_dir/current" ]; then
            read -r observed_current < "$job_dir/current" || true
        fi
        if [ "$observed_current" != "$job_id" ]; then
            requested_state=
            requested_value=
            if [ -f "$result_file" ]; then
                read -r requested_state requested_value < "$result_file" || true
            fi
            flock -u 9
            if [ "$requested_state" = 'done' ] && [ "$requested_value" -eq 0 ]; then
                exit 0
            fi
            exit 1
        fi
        read_state
        if [ "$state" = 'done' ]; then
            flock -u 9
            [ "$value" -eq 0 ] && exit 0
            exit 1
        fi
        if [ "$state" = running ] && ! tmux has-session -t "$session" 2>/dev/null; then
            write_state 'done 125'
            write_result "$job_id" 'done 125'
            flock -u 9
            exit 1
        fi
        if [ "$state" = starting ] && ! tmux has-session -t "$session" 2>/dev/null; then
            starting_checks=$((starting_checks + 1))
            if [ "$starting_checks" -ge 6 ]; then
                write_state 'done 125'
                write_result "$job_id" 'done 125'
                flock -u 9
                exit 1
            fi
        else
            starting_checks=0
        fi
        flock -u 9
        sleep 5
    done
fi

echo "Attached to the remote update. Press Ctrl+B, then D to stop watching; the update will continue."
flock -u 9
tmux attach-session -t "$session"
attach_rc=$?

# A normal detach or pane exit returns here. Read the durable result rather
# than trusting tmux's status, which does not carry the pane's exit code.
read_state
if [ "$state" = 'done' ]; then
    if [ "$value" -eq 0 ]; then
        exit 0
    fi
    echo "Remote update failed with exit status $value." >&2
    exit 1
fi
[ "$attach_rc" -eq 0 ] && exit "$JOB_DETACHED"
exit "$JOB_RETRY"
