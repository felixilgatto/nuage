#!/bin/sh
# Stands in for `rclone config encryption set|check` in the tests of
# src/secrets.rs: the "encrypted" file holds its password in clear.
header="# Encrypted rclone configuration File"
case "$3" in
set) printf '%s\n%s\n' "$header" "$NUAGE_RCLONE_CONFIG_PASS" >"$RCLONE_CONFIG" ;;
check) [ "$(sed -n 2p "$RCLONE_CONFIG")" = "$NUAGE_RCLONE_CONFIG_PASS" ] ;;
*) exit 2 ;;
esac
