import { createHash, generateKeyPairSync } from "node:crypto";
import { cloudflareTest } from "@cloudflare/vitest-plugin";
import { defineConfig } from "vitest/config";

export const sha256 = (value: string) => createHash("sha256").update(value).digest("hex");

const TEST_GCP_RSA_PEM = generateKeyPairSync("rsa", {
  modulusLength: 2048,
  privateKeyEncoding: { type: "pkcs8", format: "pem" },
  publicKeyEncoding: { type: "spki", format: "pem" },
}).privateKey;

export function makeGcpKeyJson(project: string, email: string): string {
  return JSON.stringify({
    type: "service_account",
    project_id: project,
    private_key_id: "0123456789abcdef",
    private_key: TEST_GCP_RSA_PEM,
    client_email: email,
    client_id: "100000000000000000001",
    auth_uri: "https://accounts.google.com/o/oauth2/auth",
    token_uri: "https://oauth2.googleapis.com/token",
  });
}

// the GCP service account key, single pinned project and fake endpoints
export const GCP_BINDINGS = {
  GCP_SERVICE_ACCOUNT_KEY: makeGcpKeyJson(
    "cl-test-project",
    "cloudlease-worker@cl-test-project.iam.gserviceaccount.com",
  ),
  GCP_PROJECT: "cl-test-project",
  GCP_SERVICE_ACCOUNT_EMAIL: "cloudlease-worker@cl-test-project.iam.gserviceaccount.com",
  GCP_API_BASE: "https://compute.gcp.test/",
  GCP_TOKEN_URL: "https://oauth2.gcp.test/token",
};

// the phoenixNAP credentials and fake API; a Worker without them refuses phoenixNAP classes
export const PHOENIXNAP_BINDINGS = {
  PNAP_CLIENT_ID: "test-pnap-client",
  PNAP_CLIENT_SECRET: "test-pnap-secret",
  PNAP_API_URL: "https://api.phoenixnap.test/",
  PNAP_TOKEN_URL: "https://auth.phoenixnap.test/token",
};

// the Latitude.sh key, project and fake API; a Worker without them refuses Latitude.sh classes
export const LATITUDE_BINDINGS = {
  LATITUDE_API_KEY: "test-latitude-key",
  LATITUDE_PROJECT: "proj_test",
  LATITUDE_API_URL: "https://api.latitude.test/",
};

// the machines Worker's own AWS keys, its one region and the fake EC2 endpoint; a Worker
// without them refuses AWS classes
export const AWS_BINDINGS = {
  AWS_ACCESS_KEY_ID: "test-aws-key",
  AWS_SECRET_ACCESS_KEY: "test-aws-secret",
  AWS_REGIONS: "us-east-1",
  AWS_EC2_URL: "https://ec2.aws.test/",
};

// the machines Worker in miniflare against the fake providers, with the suite's classes and
// client tokens "client-homebased" and "client-other"
export function machinesConfig(include: string[], extraBindings: Record<string, string>) {
  return defineConfig({
    plugins: [
      cloudflareTest({
        wrangler: {
          configPath: "apps/machines/wrangler.jsonc",
        },
        miniflare: {
          bindings: {
            DIGITALOCEAN_DISABLED: "false",
            DIGITALOCEAN_TOKEN: "test-provider-token",
            DIGITALOCEAN_API_URL: "https://api.digitalocean.test/v2",
            CLOUDLEASE_TAG_PREFIX: "clm",
            HOURLY_SPEND_CAP_CENTS: "100",
            NTFY_URL: "https://ntfy.test/cloudlease-alerts",
            NTFY_TOKEN: "test-ntfy-token",
            CLIENT_TOKENS: JSON.stringify({
              homebased: sha256("client-homebased"),
              other: sha256("client-other"),
            }),
            // clear wrangler.jsonc's live GCP pins so bare/nodo suites see GCP unconfigured
            // unless extraBindings supplies GCP_BINDINGS
            GCP_PROJECT: "",
            GCP_SERVICE_ACCOUNT_EMAIL: "",
            ...extraBindings,
            // an AWS Spot instance, billed per second; one fleet offers the two types of the
            // committed catalog that meet these requirements, Graviton c7g.4xlarge and x86
            // c8a.4xlarge, in two zones
            MACHINES_CLASSES_SPOT: {
              spot: {
                provider: "aws",
                region: "us-east-1",
                requirements: {
                  architectures: ["x86_64", "arm64"],
                  vcpus: { min: 16, max: 16 },
                  memory_gib: { min: 32, max: 32 },
                  local_storage: "excluded",
                  min_network_gbps: 7,
                  exclude_types: ["c6*", "c7gn*", "c8g*", "c8i*", "c9*"],
                },
                // the 20 GiB root and public IPv4 address add $0.007381 an hour, within the price
                root_volume_gib: 20,
                spot_max_price_usd: "0.022",
                price_per_hour_usd: "0.03",
                max_hours: 12,
              },
            },
            MACHINES_CLASSES_GCP: {
              "gcp-spot": {
                provider: "gcp",
                machine_type: "n2-standard-4",
                zones: ["us-central1-a", "us-east1-b"],
                provisioning: "spot",
                boot_disk_gib: 50,
                price_per_hour_usd: "0.02",
                max_hours: 12,
              },
              "gcp-od": {
                provider: "gcp",
                machine_type: "e2-standard-4",
                zones: ["us-central1-a"],
                provisioning: "on_demand",
                boot_disk_gib: 50,
                price_per_hour_usd: "0.02",
                max_hours: 12,
              },
              "gcp-flex": {
                provider: "gcp",
                machine_type: "g2-standard-4",
                zones: ["us-central1-a", "us-east1-b"],
                provisioning: "flex_start",
                boot_disk_gib: 100,
                local_ssd_count: 1,
                gvnic: true,
                price_per_hour_usd: "0.03",
                max_hours: 12,
              },
              "gcp-flex-q": {
                provider: "gcp",
                machine_type: "g2-standard-4",
                zones: ["us-central1-a", "us-east1-b"],
                provisioning: "flex_start",
                flex_queue_secs: 600,
                boot_disk_gib: 100,
                price_per_hour_usd: "0.03",
                max_hours: 12,
              },
            },
            MACHINES_CONFIG: {
              api_base: "https://machines.test",
              max_run_hours: 24,
              max_machines_per_run: 8,
              run_spend_cap_usd: "0.05",
              classes: {
                small: {
                  region: "nyc3",
                  size: "s-1vcpu-1gb",
                  image: "ubuntu-24-04-x64",
                  price_per_hour_usd: "0.01",
                  max_hours: 12,
                },
                // more per hour than the whole hourly cap, so the gate always refuses it
                huge: {
                  region: "nyc3",
                  size: "c-48",
                  image: "ubuntu-24-04-x64",
                  price_per_hour_usd: "1.50",
                  needs_raised_cap: true,
                  max_hours: 12,
                },
                // billed by the started hour, so a minimum is a whole hour's $0.02
                metal: {
                  provider: "phoenixnap",
                  server_type: "s2.c2.large",
                  locations: ["SEA", "NLD"],
                  os: "ubuntu/jammy",
                  ssh_key_ids: ["5fa54d1e91867c03a0a7b4a4"],
                  price_per_hour_usd: "0.02",
                  max_hours: 12,
                },
                // a Latitude.sh server, billed by the started hour until its rounding is known
                lat: {
                  provider: "latitude",
                  plan: "m4-metal-medium",
                  sites: ["DAL", "CHI"],
                  operating_system: "ubuntu_24_04_x64_lts",
                  price_per_hour_usd: "0.02",
                  max_hours: 12,
                },
              },
              // the AWS and GCP classes come from class vars, as the deployed catalog's do
              class_vars: ["MACHINES_CLASSES_SPOT", "MACHINES_CLASSES_GCP"],
              gcp_launch: {
                project: "cl-test-project",
                service_account_email: "cloudlease-worker@cl-test-project.iam.gserviceaccount.com",
                network: "global/networks/cloudlease-machines",
                vm_service_account: "cloudlease-vm@cl-test-project.iam.gserviceaccount.com",
                external_ip: true,
                image: "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64",
                boot_disk_type: "pd-balanced",
              },
              aws_launch: {
                "us-east-1": {
                  zones: [
                    { zone: "us-east-1a", subnet_id: "subnet-0123456789abcdef0" },
                    { zone: "us-east-1b", subnet_id: "subnet-0123456789abcdef1" },
                  ],
                  images: {
                    x86_64: { image_id: "ami-0123456789abcdef0" },
                    arm64: { image_id: "ami-0123456789abcdef1", root_device_name: "/dev/xvda" },
                  },
                  launch_template_id: "lt-0123456789abcdef0",
                  launch_template_version: 3,
                },
              },
              apps: {
                homebased: {
                  classes: ["small", "huge", "metal", "lat", "spot", "gcp-spot", "gcp-od", "gcp-flex", "gcp-flex-q"],
                },
                other: { classes: ["small"] },
              },
            },
          },
        },
      }),
    ],
    test: {
      include,
      testTimeout: 15_000,
    },
  });
}
