#!/bin/sh
# Writes the instance-type catalog an AWS class's requirements are matched against, for one
# region, from read-only EC2 calls: DescribeInstanceTypes and DescribeInstanceTypeOfferings.
#
#   infra/aws-machines/catalog.sh us-east-1 >crates/cloudlease-machines/catalog/aws-us-east-1.tsv
#
# Only current-generation types that EC2 sells as Spot and that run x86_64 or arm64 are
# listed, one per line, sorted by name, so a regenerated catalog diffs cleanly. Run it with
# any profile that may describe EC2, then `cargo test -p cloudlease-machines`: the committed
# config's classes must still match between 1 and 300 pools each.
set -eu

region=${1:?usage: catalog.sh REGION}

types=$(mktemp)
offerings=$(mktemp)
trap 'rm -f "$types" "$offerings"' EXIT

aws ec2 describe-instance-types --region "$region" --output json \
	--filters Name=current-generation,Values=true Name=supported-usage-class,Values=spot \
	>"$types"
aws ec2 describe-instance-type-offerings --region "$region" --output json \
	--location-type availability-zone >"$offerings"

printf '# EC2 instance types in %s: current generation, sold as Spot, x86_64 or arm64\n' "$region"
printf '# from DescribeInstanceTypes and DescribeInstanceTypeOfferings on %s; regenerate with\n' "$(date -u +%Y-%m-%d)"
printf '# infra/aws-machines/catalog.sh %s\n' "$region"
printf '# type\tarchitecture\tvcpus\tmemory_mib\tlocal_storage\tnetwork_gbps\tflags\tzones\n'

jq -r --arg region "$region" --slurpfile offerings "$offerings" '
	($offerings[0].InstanceTypeOfferings
		| group_by(.InstanceType)
		| map({ key: .[0].InstanceType, value: (map(.Location | ltrimstr($region)) | sort | join(",")) })
		| from_entries) as $zones
	| .InstanceTypes[]
	| (.ProcessorInfo.SupportedArchitectures | map(select(. == "x86_64" or . == "arm64")) | first) as $arch
	| select($arch != null and ($zones[.InstanceType] // "") != "")
	| [
		.InstanceType,
		$arch,
		.VCpuInfo.DefaultVCpus,
		.MemoryInfo.SizeInMiB,
		(if .InstanceStorageInfo == null then "none"
			else ((.InstanceStorageInfo.Disks | map(.Type) | unique | join("+")) + ":" + (.InstanceStorageInfo.TotalSizeInGB | tostring))
			end),
		(.NetworkInfo.NetworkCards // [] | map(.BaselineBandwidthInGbps // 0) | add // 0),
		([
			(if .BurstablePerformanceSupported then "burstable" else empty end),
			(if .BareMetal then "metal" else empty end),
			(if (.GpuInfo // .FpgaInfo // .InferenceAcceleratorInfo // .NeuronInfo // .MediaAcceleratorInfo) != null then "accelerator" else empty end)
		] | if length == 0 then "-" else join(",") end),
		$zones[.InstanceType]
	]
	| @tsv
' "$types" | sort
