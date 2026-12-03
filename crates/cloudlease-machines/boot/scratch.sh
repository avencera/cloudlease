#!/bin/sh
# Mounts build scratch at /scratch (or $1), as root, when a machine's boot data asks for
# prepare.scratch; cloudlease installs it as /usr/local/sbin/cloudlease-scratch.
#
# Every local NVMe instance-store disk of an AWS type is striped into one RAID 0 array (a
# single disk is used as is) and formatted ext4. A type without instance store, such as c8a or
# c7a, and any other provider's machine get a plain directory on the root volume instead, so
# one boot works for every type a class offers.
# Instance store is erased when the instance stops or terminates, which a one-time Spot
# machine only does at its end, so nothing on it outlives the lease.
set -eu

mount_point=${1:-/scratch}

if mountpoint -q "$mount_point"; then
	exit 0
fi

# EC2 reports instance-store disks with this model and EBS volumes as Amazon Elastic Block
# Store, so the root volume is never picked up; lsblk runs alone so its failure stops us
devices=$(lsblk -dnpo NAME,MODEL)
disks=$(printf '%s\n' "$devices" | awk '/Amazon EC2 NVMe Instance Storage/ { print $1 }')
count=$(printf '%s\n' "$disks" | grep -c . || true)

mkdir -p "$mount_point"

if [ "$count" -eq 0 ]; then
	chmod 1777 "$mount_point"
	echo "scratch: no instance store, using the root volume at $mount_point"
	exit 0
fi

# instance store survives a reboot, so a second run mounts the scratch it made before instead
# of formatting it again; udev reassembles an array, though perhaps under another md name
if existing=$(blkid -L scratch 2>/dev/null) && [ -n "$existing" ]; then
	mount -o noatime "$existing" "$mount_point"
	echo "scratch: mounted the existing scratch $existing at $mount_point"
	exit 0
fi

if [ "$count" -eq 1 ]; then
	device=$disks
else
	if ! command -v mdadm >/dev/null 2>&1; then
		export DEBIAN_FRONTEND=noninteractive
		# apt's locks may be held at first boot, as in cloudlease-toolchain
		apt="apt-get -q -o DPkg::Lock::Timeout=300 -o Acquire::Retries=3"
		tries=0
		until $apt update; do
			tries=$((tries + 1))
			if [ "$tries" -ge 30 ]; then
				echo "scratch: apt-get update failed" >&2
				exit 1
			fi
			sleep 10
		done
		$apt install -y mdadm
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
