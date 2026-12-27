#!/bin/sh
# Run on the Docker host. Only the default SQLite location is supported.
set -eu
umask 077
container=${1:-sub-manager-lite}
inspect() { docker container inspect --format "$1" "$container"; }
fail() { echo "$*" >&2; exit 1; }

image=$(inspect '{{.Image}}')
owner=$(inspect '{{.Config.User}}')
mount=$(inspect '{{range .Mounts}}{{if eq .Destination "/data"}}{{.RW}}{{end}}{{end}}')
[ "$mount" = true ] || fail 'A writable /data mount is required. Check the Docker volume configuration.'
printf '%s\n' "$owner" | grep -Eq '^[1-9][0-9]*:[0-9]+$' || fail 'Expected a numeric non-root UID:GID for the service.'

# Reuse the installed image and existing mount, independent of the current directory.
helper() {
    docker run --rm --pull=never --network none --read-only --cap-drop ALL \
        --security-opt no-new-privileges:true --volumes-from "$container" \
        --entrypoint /bin/sh "$@"
}
as_admin() {
    helper --user 0:0 --cap-add CHOWN --cap-add DAC_OVERRIDE --cap-add FOWNER "$image" -ec "$1" sh "$owner"
}
check_access() {
    helper --user "$owner" "$image" -ec '
        cd /data
        for f in sub_manager.db sub_manager.db-wal sub_manager.db-shm sub_manager.db-journal; do
            [ ! -L "$f" ] || exit 1
            [ ! -e "$f" ] || { [ -r "$f" ] && [ -w "$f" ]; } || exit 1
        done
        probe=$(mktemp .permission-check.XXXXXX)
        rm -f "$probe"
    '
}

echo "Container: $container, user: $owner"
as_admin '
    cd /data
    [ -f sub_manager.db ] || { echo "Missing /data/sub_manager.db" >&2; exit 1; }
    ls -ldn . sub_manager.db
'
if check_access; then
    echo 'SQLite paths are already writable. No permissions changed.'
    exit 0
fi

backup=$(mktemp ./sub-manager-backup.XXXXXXXX)
running=$(inspect '{{.State.Running}}')
if [ "$running" = true ]; then docker stop "$container" >/dev/null; fi
echo "Saving SQLite files to $backup (tar)"
as_admin '
    cd /data
    set -- sub_manager.db
    for f in sub_manager.db sub_manager.db-wal sub_manager.db-shm sub_manager.db-journal; do
        [ ! -L "$f" ] || exit 1
        [ -e "$f" ] || continue
        [ -f "$f" ] && [ "$(stat -c %h "$f")" = 1 ] || exit 1
        [ "$f" = sub_manager.db ] || set -- "$@" "$f"
    done
    tar -cf - "$@"
' > "$backup"
tar -tf "$backup" >/dev/null || fail 'Backup verification failed. Permissions unchanged.'
as_admin '
    cd /data
    for f in sub_manager.db sub_manager.db-wal sub_manager.db-shm sub_manager.db-journal; do
        [ ! -L "$f" ] || exit 1
        [ -e "$f" ] || continue
        [ -f "$f" ] && [ "$(stat -c %h "$f")" = 1 ] || exit 1
        chown "$1" "$f"
        chmod u+rw "$f"
    done
    chown "$1" .
    chmod u+rwx .
'
check_access || fail 'Still not writable. Check the mount, host ACLs and filesystem.'
echo "Permissions repaired for $owner. Keep the backup at $backup."
if [ "$running" = true ]; then docker start "$container"; fi
