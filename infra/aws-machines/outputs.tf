output "iam_user_name" {
  description = "The machines Worker's IAM user; create its access key outside Terraform"
  value       = aws_iam_user.worker.name
}

output "iam_policy_arns" {
  description = "Managed policies attached to the IAM user"
  value       = { for name, policy in aws_iam_policy.worker : name => policy.arn }
}

output "security_group_id" {
  description = "The outbound-only security group AWS classes launch into"
  value       = aws_security_group.machines.id
}

output "launch_template_id" {
  description = "The launch template every AWS class launches from; it holds the security group"
  value       = aws_launch_template.machines.id
}

output "class_fields" {
  description = "The region, zones, AMIs and launch template of aws_launch in MACHINES_CONFIG"
  value = {
    provider = "aws"
    region   = var.aws_region
    images = {
      for architecture, image in data.aws_ami.ubuntu : architecture => {
        image_id         = image.id
        root_device_name = image.root_device_name
      }
    }
    launch_template_id      = aws_launch_template.machines.id
    launch_template_version = aws_launch_template.machines.latest_version
    zones = [
      for zone in var.availability_zones : {
        zone      = zone
        subnet_id = aws_subnet.machines[zone].id
      }
    ]
  }
}

output "staging_network" {
  description = "The VPC and route table infra/aws-staging attaches its S3 gateway endpoint to"
  value = {
    region         = var.aws_region
    vpc_id         = aws_vpc.machines.id
    route_table_id = aws_route_table.machines.id
  }
}
