#!/bin/bash
# Copy the current experiment's database from the device into $1 (a directory).
set -e
E=$(ssh chibio '/root/chibio/bin/chibioctl experiment current' 2>/dev/null | awk '{print $1}' | tail -1)
mkdir -p "$1"; rm -f "$1"/experiment.sqlite*
scp -q "chibio:/root/chibio/data/experiments/$E/experiment.sqlite*" "$1"/
echo "$E"
