#!/bin/sh
# Mounts build scratch at /scratch (or $1), as root, when prepare.scratch is set;
# installed as /usr/local/sbin/cloudlease-scratch. Stripes local NVMe scratch disks
# (AWS instance store or GCP local SSD) into RAID 0 ext4, or uses a root directory.
set -eu

mount_point=${1:-/scratch}

if mountpoint -q "$mount_point"; then
	exit 0
fi

# EC2 instance store: "Amazon EC2 NVMe Instance Storage" (not EBS).
# GCP local SSD: exact model "nvme_card" (not "nvme_card-pd") or "Google EphemeralDisk",
# with /dev/disk/by-id/google-local-nvme-ssd-* fallback. lsblk runs alone so failure stops us.
devices=$(lsblk -dnpo NAME,MODEL)
disks=$(printf '%s\n' "$devices" | awk '/Amazon EC2 NVMe Instance Storage|Google EphemeralDisk/ || ($2 == "nvme_card" && NF == 2) { print $1 }')
if [ -z "$disks" ]; then
	for link in /dev/disk/by-id/google-local-nvme-ssd-*; do
		[ -e "$link" ] || continue
		case "$link" in *-part*) continue ;; esac
		dev=$(readlink -f "$link") || continue
		disks=$(printf '%s\n%s' "$disks" "$dev")
	done
	disks=$(printf '%s\n' "$disks" | awk 'NF && !seen[$0]++')
fi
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
