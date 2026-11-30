#!/bin/sh
# Mounts build scratch at /scratch (or $1) on an AWS machine, as root, from its boot commands.
#
# Every local NVMe instance-store disk is striped into one RAID 0 array (a single disk is used
# as is) and formatted ext4. A type without instance store, such as c8a or c7a, gets a plain
# directory on its root volume instead, so one boot works for every type a class offers.
# Instance store is erased when the instance stops or terminates, which a one-time Spot
# machine only does at its end, so nothing on it outlives the lease.
set -eu

mount_point=${1:-/scratch}

if mountpoint -q "$mount_point"; then
	exit 0
fi

# EC2 reports instance-store disks with this model and EBS volumes as Amazon Elastic Block
# Store, so the root volume is never picked up
disks=$(lsblk -dnpo NAME,MODEL | awk '/Amazon EC2 NVMe Instance Storage/ { print $1 }')
count=$(printf '%s\n' "$disks" | grep -c . || true)

mkdir -p "$mount_point"

if [ "$count" -eq 0 ]; then
	chmod 1777 "$mount_point"
	echo "scratch: no instance store, using the root volume at $mount_point"
	exit 0
fi

if [ "$count" -eq 1 ]; then
	device=$disks
else
	if ! command -v mdadm >/dev/null 2>&1; then
		apt-get update -q
		DEBIAN_FRONTEND=noninteractive apt-get install -y -q mdadm
	fi
	device=/dev/md/scratch
	# shellcheck disable=SC2086 # one word per disk
	mdadm --create "$device" --run --level=0 --raid-devices="$count" $disks
fi

# instance store arrives trimmed, so skipping discard makes mkfs take seconds on terabytes
mkfs.ext4 -F -q -m 0 -L scratch -E nodiscard,lazy_itable_init=1,lazy_journal_init=1 "$device"
mount -o noatime "$device" "$mount_point"
chmod 1777 "$mount_point"
echo "scratch: $count instance-store disk(s) mounted at $mount_point ($(df -h --output=size "$mount_point" | tail -n 1 | tr -d ' '))"
