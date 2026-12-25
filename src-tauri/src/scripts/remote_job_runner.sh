#!/usr/bin/env bash
set +e

job_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
job_id=$(cat "$job_dir/current")
tmux set-window-option -t "$TMUX_PANE" remain-on-exit off
exec > >(tee -a "$job_dir/output-$job_id.log") 2>&1

write_state() {
    printf '%s\n' "$1" > "$job_dir/state.next" && mv "$job_dir/state.next" "$job_dir/state"
    printf '%s\n' "$1" > "$job_dir/results/$job_id.next" \
        && mv "$job_dir/results/$job_id.next" "$job_dir/results/$job_id"
}

write_state running
update_command=$(base64 -d < "$job_dir/command.b64")
bash -lc "$update_command"
rc=$?

if [ "$rc" -eq 0 ] && [ "$(cat "$job_dir/restart")" = 1 ]; then
    delay=$(cat "$job_dir/restart-delay")
    if [ "$delay" -gt 0 ]; then
        echo "Rebooting in ${delay}s (Ctrl+C to cancel)..."
        sleep "$delay"
        rc=$?
    fi

    if [ "$rc" -eq 0 ]; then
        boot_id=$(cat /proc/sys/kernel/random/boot_id)
        write_state "rebooting $boot_id"
        sudo reboot
        rc=$?
        if [ "$rc" -eq 0 ]; then
            # Keep the tmux pane and `rebooting` state alive until systemd
            # actually takes the machine down. A successful reboot request can
            # return before shutdown begins.
            while true; do sleep 60; done
        fi
    fi
fi

if [ "$rc" -eq 0 ]; then
    echo
    echo "Remote update finished."
else
    echo
    echo "Remote update failed with exit status $rc."
fi
write_state "done $rc"
sleep 1
exit "$rc"
