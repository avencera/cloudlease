// a stateful fake of the EC2 Query actions cloudlease uses, installed over the isolate's
// global fetch so the Rust Worker and its Durable Objects call it

import { vi } from "vitest";

export const EC2_ORIGIN = "https://ec2.aws.test";
const ACCESS_KEY_ID = "test-aws-key";

export interface Tag {
  key: string;
  value: string;
}

export interface Instance {
  id: string;
  state: "pending" | "running" | "shutting-down" | "terminated";
  instanceType: string;
  zone: string;
  subnetId: string;
  imageId: string;
  // the security group comes from the launch template, which a fleet cannot override
  launchTemplate: string;
  userData: string;
  rootDevice: string;
  rootVolumeGib: number;
  // null when the override leaves gp3's baseline to EC2
  rootIops: number | null;
  rootThroughputMibps: number | null;
  rootEncrypted: boolean;
  httpTokens: string;
  spotType: string;
  interruptionBehavior: string;
  allocationStrategy: string | null;
  maxPrice: string | null;
  spotRequestId: string | null;
  tags: Tag[];
}

// one launch template override of a CreateFleet call
export interface Pool {
  instanceType: string;
  zone: string;
  subnetId: string;
}

export interface SpotRequest {
  id: string;
  instanceId: string;
  state: "active" | "closed" | "cancelled";
  type: string;
  interruptionBehavior: string;
  tags: Tag[];
}

// one change of a Spot pool's price, as DescribeSpotPriceHistory reports it
export interface SpotPriceChange {
  instanceType: string;
  zone: string;
  at: number;
  price: string;
}

// the price every pool has had since long before any test, unless a test sets its own
export const DEFAULT_SPOT_PRICE = "0.015000";
const DEFAULT_PRICE_SINCE = Date.UTC(2026, 0, 1);

export class FakeEc2 {
  readonly instances = new Map<string, Instance>();
  readonly spotRequests = new Map<string, SpotRequest>();
  // every action, as `Action detail`
  readonly log: string[] = [];
  // instance types, zones or `type@zone` pairs with no Spot capacity
  readonly noCapacity = new Set<string>();
  // the pools of each CreateFleet call, as `type@zone`, in the order sent
  readonly fleets: string[][] = [];
  // fails every instance list, as during an EC2 outage
  failLists = false;
  // price changes by pool; a pool with none has had DEFAULT_SPOT_PRICE all along
  readonly spotPrices: SpotPriceChange[] = [];
  // refuses every price history read, as for a role without ec2:DescribeSpotPriceHistory
  refuseSpotPrices = false;
  // fails every price history read, as during an EC2 outage
  failSpotPrices = false;
  // the most prices one page holds, below EC2's own to make the Worker page
  spotPricePage = 2;
  // awaited before the next call is answered, then cleared
  beforeAnswer: ((action: string) => Promise<void>) | undefined;
  // client token to the response the first call got, like EC2's idempotent CreateFleet
  private readonly tokens = new Map<string, string>();
  private nextId = 1;

  addInstance(tags: Tag[], state: Instance["state"] = "running", pool = { instanceType: "c8a.4xlarge", zone: "us-east-1a" }): string {
    const id = this.newId("i");
    const spotRequestId = this.newId("sir");
    this.instances.set(id, {
      id,
      state,
      instanceType: pool.instanceType,
      zone: pool.zone,
      subnetId: "subnet-0123456789abcdef0",
      imageId: "ami-0123456789abcdef0",
      launchTemplate: "lt-0123456789abcdef0:1",
      userData: "",
      rootDevice: "/dev/sda1",
      rootVolumeGib: 8,
      rootIops: null,
      rootThroughputMibps: null,
      rootEncrypted: true,
      httpTokens: "required",
      spotType: "one-time",
      interruptionBehavior: "terminate",
      allocationStrategy: null,
      maxPrice: null,
      spotRequestId,
      tags,
    });
    this.spotRequests.set(spotRequestId, {
      id: spotRequestId,
      instanceId: id,
      state: "active",
      type: "one-time",
      interruptionBehavior: "terminate",
      tags,
    });
    return id;
  }

  // reclaims an instance as EC2 does when it needs the Spot capacity back: a one-time
  // request that terminates on interruption closes, and its instance is terminated
  interrupt(id: string): void {
    const instance = this.instances.get(id);
    if (instance === undefined) {
      throw new Error(`no instance ${id}`);
    }
    instance.state = "terminated";
    const request = instance.spotRequestId === null ? undefined : this.spotRequests.get(instance.spotRequestId);
    if (request !== undefined) {
      request.state = "closed";
    }
  }

  named(name: string): Instance | undefined {
    return [...this.instances.values()].find((instance) => instance.tags.some((tag) => tag.key === "Name" && tag.value === name));
  }

  launches(): string[] {
    return this.log.filter((entry) => entry.startsWith("CreateFleet "));
  }

  terminationsOf(...ids: string[]): string[] {
    return this.log.filter((entry) => entry.startsWith("TerminateInstances ") && ids.some((id) => entry.endsWith(id)));
  }

  install(): void {
    const originalFetch = globalThis.fetch;

    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      const request = input instanceof Request ? input : new Request(input, init);
      if (new URL(request.url).origin !== EC2_ORIGIN) {
        return originalFetch(input, init);
      }
      // the Worker signs with SigV4 under its own key for the region it calls
      const authorization = request.headers.get("authorization") ?? "";
      if (!authorization.startsWith(`AWS4-HMAC-SHA256 Credential=${ACCESS_KEY_ID}/`) || !authorization.includes("/ec2/aws4_request")) {
        return error(401, "AuthFailure", "AWS was not able to validate the provided access credentials");
      }

      const params = new URLSearchParams(new TextDecoder().decode(await request.arrayBuffer()));
      const pause = this.beforeAnswer;
      if (pause !== undefined) {
        // runs once, while the Worker waits on this call, so a test can act in between
        this.beforeAnswer = undefined;
        await pause(params.get("Action") ?? "");
      }
      return this.handle(params);
    });
  }

  private newId(prefix: string): string {
    return `${prefix}-${(this.nextId++).toString(16).padStart(17, "0")}`;
  }

  private handle(params: URLSearchParams): Response {
    const action = params.get("Action") ?? "";
    switch (action) {
      case "CreateFleet":
        return this.createFleet(params);
      case "DescribeInstances":
        return this.describeInstances(params);
      case "TerminateInstances": {
        const id = params.get("InstanceId.1") ?? "";
        this.log.push(`TerminateInstances ${id}`);
        const instance = this.instances.get(id);
        if (instance === undefined) {
          return error(400, "InvalidInstanceID.NotFound", `The instance ID '${id}' does not exist`);
        }
        instance.state = "terminated";
        const request = instance.spotRequestId === null ? undefined : this.spotRequests.get(instance.spotRequestId);
        if (request !== undefined && request.type === "one-time") {
          request.state = "closed";
        }
        return xml("TerminateInstancesResponse", "");
      }
      case "DescribeSpotPriceHistory":
        return this.describeSpotPriceHistory(params);
      case "DescribeSpotInstanceRequests":
        return this.describeSpotRequests(params);
      case "CancelSpotInstanceRequests": {
        const id = params.get("SpotInstanceRequestId.1") ?? "";
        this.log.push(`CancelSpotInstanceRequests ${id}`);
        const request = this.spotRequests.get(id);
        // the Worker's policy lets it cancel only a request with its managed tags
        if (request !== undefined && !request.tags.some((tag) => tag.key.endsWith("-managed"))) {
          return error(403, "UnauthorizedOperation", "You are not authorized to perform this operation.");
        }
        if (request !== undefined) {
          request.state = "cancelled";
        }
        return xml("CancelSpotInstanceRequestsResponse", "");
      }
      default:
        return error(400, "InvalidAction", `unexpected action ${action}`);
    }
  }

  private refuses(pool: Pool): boolean {
    return this.noCapacity.has(pool.instanceType) || this.noCapacity.has(pool.zone) || this.noCapacity.has(`${pool.instanceType}@${pool.zone}`);
  }

  // an instant fleet of one Spot instance: it launches in the first pool, by the order sent,
  // that has capacity, where EC2 would weigh price and capacity, and lists every pool it
  // passed over in its error set
  private createFleet(params: URLSearchParams): Response {
    const pools = overridesOf(params);
    this.log.push(`CreateFleet ${pools.map((pool) => `${pool.instanceType}@${pool.zone}`).join(",")}`);
    this.fleets.push(pools.map((pool) => `${pool.instanceType}@${pool.zone}`));
    const invalid = invalidFleet(params, pools);
    if (invalid !== undefined) {
      return error(400, "InvalidParameterValue", invalid);
    }
    const token = params.get("ClientToken") ?? "";
    const replayed = this.tokens.get(token);
    if (replayed !== undefined) {
      return fleetResponse(replayed);
    }

    const template = "LaunchTemplateConfigs.1.LaunchTemplateSpecification";
    const errors: string[] = [];
    let launched: string | undefined;
    for (const [index, pool] of pools.entries()) {
      if (this.refuses(pool)) {
        errors.push(fleetError("InsufficientInstanceCapacity", "There is no Spot capacity available that matches your request.", pool));
        continue;
      }

      const override = `LaunchTemplateConfigs.1.Overrides.${index + 1}`;
      const device = `${override}.BlockDeviceMapping.1`;
      const id = this.newId("i");
      const spotRequestId = this.newId("sir");
      const instance: Instance = {
        id,
        state: "pending",
        instanceType: pool.instanceType,
        zone: pool.zone,
        subnetId: pool.subnetId,
        imageId: params.get(`${override}.ImageId`) ?? "",
        launchTemplate: `${params.get(`${template}.LaunchTemplateId`)}:${params.get(`${template}.Version`)}`,
        userData: atob(params.get(`${template}.LaunchTemplateSpecificationUserData`) ?? ""),
        rootDevice: params.get(`${device}.DeviceName`) ?? "",
        rootVolumeGib: Number(params.get(`${device}.Ebs.VolumeSize`)),
        rootIops: optionalNumber(params.get(`${device}.Ebs.Iops`)),
        rootThroughputMibps: optionalNumber(params.get(`${device}.Ebs.Throughput`)),
        rootEncrypted: params.get(`${device}.Ebs.Encrypted`) === "true",
        httpTokens: params.get(`${override}.MetadataOptions.HttpTokens`) ?? "optional",
        // an instant fleet's Spot request is always one-time
        spotType: "one-time",
        interruptionBehavior: params.get("SpotOptions.InstanceInterruptionBehavior") ?? "",
        allocationStrategy: params.get("SpotOptions.AllocationStrategy"),
        maxPrice: params.get(`${override}.MaxPrice`),
        spotRequestId,
        // EC2 adds its own launch template and fleet tags to a fleet's instance
        tags: [
          ...taggedAs(params, "instance"),
          { key: "aws:ec2launchtemplate:id", value: params.get(`${template}.LaunchTemplateId`) ?? "" },
          { key: "aws:ec2launchtemplate:version", value: params.get(`${template}.Version`) ?? "" },
          { key: "aws:ec2:fleet-id", value: `fleet-${spotRequestId}` },
        ],
      };
      this.instances.set(id, instance);
      // a fleet cannot tag its Spot request
      this.spotRequests.set(spotRequestId, {
        id: spotRequestId,
        instanceId: id,
        state: "active",
        type: "one-time",
        interruptionBehavior: instance.interruptionBehavior,
          tags: [],
      });
      // an instant fleet reports the instance's zone and subnet beside the override too
      launched =
        `<item><instanceIds><item>${id}</item></instanceIds><instanceType>${pool.instanceType}</instanceType>` +
        `<availabilityZone>${pool.zone}</availabilityZone><subnetId>${pool.subnetId}</subnetId>` +
        `${launchTemplateAndOverrides(pool)}<lifecycle>spot</lifecycle></item>`;
      break;
    }

    const body =
      `<fleetId>${this.newId("fleet")}</fleetId><errorSet>${errors.join("")}</errorSet>` +
      `<fleetInstanceSet>${launched ?? ""}</fleetInstanceSet>`;
    this.tokens.set(token, body);
    return fleetResponse(body);
  }

  private describeInstances(params: URLSearchParams): Response {
    const id = params.get("InstanceId.1");
    this.log.push(id === null ? "DescribeInstances" : `DescribeInstances ${id}`);
    if (id !== null) {
      const instance = this.instances.get(id);
      if (instance === undefined) {
        return error(400, "InvalidInstanceID.NotFound", `The instance ID '${id}' does not exist`);
      }
      return describeResponse([instance]);
    }
    if (this.failLists) {
      return error(503, "Unavailable", "The service is unavailable");
    }

    const filter = params.get("Filter.1.Name") ?? "";
    const value = params.get("Filter.1.Value.1") ?? "";
    const matches = (instance: Instance) => {
      if (filter === "tag-key") {
        return instance.tags.some((tag) => tag.key === value);
      }
      const key = filter.replace(/^tag:/, "");
      return instance.tags.some((tag) => tag.key === key && tag.value === value);
    };
    return describeResponse([...this.instances.values()].filter(matches));
  }

  // like EC2, the answer holds the price in effect at the start and every change up to the end,
  // newest first, a page at a time, and its last page carries an empty next token
  private describeSpotPriceHistory(params: URLSearchParams): Response {
    const instanceType = params.get("InstanceType.1") ?? "";
    const zone = params.get("AvailabilityZone") ?? "";
    this.log.push(`DescribeSpotPriceHistory ${instanceType}@${zone}`);
    if (this.refuseSpotPrices) {
      return error(403, "UnauthorizedOperation", "You are not authorized to perform this operation.");
    }
    if (this.failSpotPrices) {
      return error(503, "Unavailable", "The service is unavailable");
    }
    if (params.get("ProductDescription.1") !== "Linux/UNIX") {
      return error(400, "InvalidParameterValue", "the product must be Linux/UNIX");
    }
    const start = Date.parse(params.get("StartTime") ?? "");
    const end = Date.parse(params.get("EndTime") ?? "");
    if (Number.isNaN(start) || Number.isNaN(end) || end < start) {
      return error(400, "InvalidParameterValue", "the time range is invalid");
    }

    const configured = this.spotPrices.filter((change) => change.instanceType === instanceType && change.zone === zone);
    const changes =
      configured.length > 0 ? [...configured] : [{ instanceType, zone, at: DEFAULT_PRICE_SINCE, price: DEFAULT_SPOT_PRICE }];
    changes.sort((left, right) => left.at - right.at);
    const inEffect = changes.filter((change) => change.at <= start).at(-1);
    const answered = changes.filter((change) => change === inEffect || (change.at > start && change.at <= end)).reverse();

    const offset = Number((params.get("NextToken") ?? "price-0").replace(/^price-/, ""));
    const page = answered.slice(offset, offset + this.spotPricePage);
    const next = offset + this.spotPricePage < answered.length ? `price-${offset + this.spotPricePage}` : "";
    const items = page
      .map(
        (change) =>
          `<item><instanceType>${change.instanceType}</instanceType><productDescription>Linux/UNIX</productDescription>` +
          `<spotPrice>${change.price}</spotPrice><timestamp>${new Date(change.at).toISOString()}</timestamp>` +
          `<availabilityZone>${change.zone}</availabilityZone></item>`,
      )
      .join("");
    return xml("DescribeSpotPriceHistoryResponse", `<spotPriceHistorySet>${items}</spotPriceHistorySet><nextToken>${next}</nextToken>`);
  }

  spotPriceReads(): string[] {
    return this.log.filter((entry) => entry.startsWith("DescribeSpotPriceHistory "));
  }

  // EC2 refuses a call that names a request that does not exist
  private describeSpotRequests(params: URLSearchParams): Response {
    const ids = indexed(params, "SpotInstanceRequestId");
    this.log.push(ids.length === 0 ? "DescribeSpotInstanceRequests" : `DescribeSpotInstanceRequests ${ids.join(",")}`);
    const missing = ids.find((id) => !this.spotRequests.has(id));
    if (missing !== undefined) {
      return error(400, "InvalidSpotInstanceRequestID.NotFound", `The spot instance request ID '${missing}' does not exist`);
    }
    const fields: Record<string, (request: SpotRequest) => string> = {
      "instance-id": (request) => request.instanceId,
    };
    const filters: [(request: SpotRequest) => string, string[]][] = [];
    for (let index = 1; params.has(`Filter.${index}.Name`); index += 1) {
      const name = params.get(`Filter.${index}.Name`) ?? "";
      const field = fields[name];
      if (field === undefined) {
        return error(400, "InvalidParameterValue", `unexpected filter ${name}`);
      }
      filters.push([field, indexed(params, `Filter.${index}.Value`)]);
    }
    const requests = [...this.spotRequests.values()].filter(
      (request) => (ids.length === 0 || ids.includes(request.id)) && filters.every(([field, values]) => values.includes(field(request))),
    );
    const items = requests
      .map(
        (request) =>
          `<item><spotInstanceRequestId>${request.id}</spotInstanceRequestId><instanceId>${request.instanceId}</instanceId>` +
          `<state>${request.state}</state><type>${request.type}</type>` +
          `<instanceInterruptionBehavior>${request.interruptionBehavior}</instanceInterruptionBehavior>${tagSet(request.tags)}</item>`,
      )
      .join("");
    return xml("DescribeSpotInstanceRequestsResponse", `<spotInstanceRequestSet>${items}</spotInstanceRequestSet>`);
  }
}

// the values of a query list such as SpotInstanceRequestId.1, SpotInstanceRequestId.2, …
function indexed(params: URLSearchParams, prefix: string): string[] {
  const values: string[] = [];
  for (let index = 1; params.has(`${prefix}.${index}`); index += 1) {
    values.push(params.get(`${prefix}.${index}`) ?? "");
  }
  return values;
}

function overridesOf(params: URLSearchParams): Pool[] {
  const pools: Pool[] = [];
  for (let index = 1; params.has(`LaunchTemplateConfigs.1.Overrides.${index}.InstanceType`); index += 1) {
    const prefix = `LaunchTemplateConfigs.1.Overrides.${index}`;
    pools.push({
      instanceType: params.get(`${prefix}.InstanceType`) ?? "",
      zone: params.get(`${prefix}.AvailabilityZone`) ?? "",
      subnetId: params.get(`${prefix}.SubnetId`) ?? "",
    });
  }
  return pools;
}

// what EC2 refuses outright, and what cloudlease must always send
// the images of the test config's aws_launch, by the architecture each is built for
const IMAGE_ARCHITECTURES: Record<string, "x86_64" | "arm64"> = {
  "ami-0123456789abcdef0": "x86_64",
  "ami-0123456789abcdef1": "arm64",
};

function invalidFleet(params: URLSearchParams, pools: Pool[]): string | undefined {
  const template = "LaunchTemplateConfigs.1.LaunchTemplateSpecification";
  const expected: Record<string, string> = {
    Type: "instant",
    "TargetCapacitySpecification.TotalTargetCapacity": "1",
    "TargetCapacitySpecification.DefaultTargetCapacityType": "spot",
    "SpotOptions.AllocationStrategy": "price-capacity-optimized",
    "SpotOptions.InstanceInterruptionBehavior": "terminate",
  };
  for (const [name, value] of Object.entries(expected)) {
    if (params.get(name) !== value) {
      return `${name} must be ${value}`;
    }
  }
  if (!/^[1-9][0-9]*$/.test(params.get(`${template}.Version`) ?? "")) {
    return "the launch template version must be pinned to a number";
  }
  if (!/^lt-[0-9a-f]{17}$/.test(params.get(`${template}.LaunchTemplateId`) ?? "")) {
    return "the launch template ID is invalid";
  }
  if (pools.length === 0 || pools.some((pool) => pool.subnetId === "" || pool.zone === "")) {
    return "every override needs a subnet and a zone";
  }
  // a Graviton type (a g after the generation, as in c7g or m8gd) boots only an arm64 image
  for (const [index, pool] of pools.entries()) {
    const image = params.get(`LaunchTemplateConfigs.1.Overrides.${index + 1}.ImageId`) ?? "";
    const architecture = IMAGE_ARCHITECTURES[image];
    if (architecture === undefined) {
      return `override ${index + 1} names no known image`;
    }
    if (architecture !== (/^[a-z]+[0-9]+g/.test(pool.instanceType) ? "arm64" : "x86_64")) {
      return `${pool.instanceType} cannot boot the ${architecture} image ${image}`;
    }
  }
  if ([...params.keys()].some((name) => name.includes("SecurityGroup") || name.includes("NetworkInterface"))) {
    return "a fleet cannot override security groups or network interfaces";
  }
  return undefined;
}

// the tags of one TagSpecification resource type
function optionalNumber(value: string | null): number | null {
  return value === null ? null : Number(value);
}

function taggedAs(params: URLSearchParams, resourceType: string): Tag[] {
  for (let index = 1; params.has(`TagSpecification.${index}.ResourceType`); index += 1) {
    if (params.get(`TagSpecification.${index}.ResourceType`) === resourceType) {
      return tagsOf(params, `TagSpecification.${index}`);
    }
  }
  return [];
}

function launchTemplateAndOverrides(pool: Pool): string {
  return (
    "<launchTemplateAndOverrides><launchTemplateSpecification><version>1</version></launchTemplateSpecification>" +
    `<overrides><instanceType>${pool.instanceType}</instanceType><availabilityZone>${pool.zone}</availabilityZone>` +
    `<subnetId>${pool.subnetId}</subnetId></overrides></launchTemplateAndOverrides>`
  );
}

function fleetError(code: string, message: string, pool: Pool): string {
  return (
    `<item><errorCode>${code}</errorCode><errorMessage>${escape(message)}</errorMessage>` +
    `${launchTemplateAndOverrides(pool)}<lifecycle>spot</lifecycle></item>`
  );
}

// EC2 answers a fleet that launched nothing with HTTP 200 and an empty instance set
function fleetResponse(body: string): Response {
  return xml("CreateFleetResponse", body);
}

function tagsOf(params: URLSearchParams, prefix: string): Tag[] {
  const tags: Tag[] = [];
  for (let index = 1; params.has(`${prefix}.Tag.${index}.Key`); index += 1) {
    tags.push({
      key: params.get(`${prefix}.Tag.${index}.Key`) ?? "",
      value: params.get(`${prefix}.Tag.${index}.Value`) ?? "",
    });
  }
  return tags;
}

function escape(value: string): string {
  return value.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
}

function tagSet(tags: Tag[]): string {
  const items = tags.map((tag) => `<item><key>${escape(tag.key)}</key><value>${escape(tag.value)}</value></item>`).join("");
  return `<tagSet>${items}</tagSet>`;
}

function xml(root: string, body: string): Response {
  return new Response(`<${root} xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><requestId>fake</requestId>${body}</${root}>`, {
    headers: { "content-type": "text/xml" },
  });
}

function error(status: number, code: string, message: string): Response {
  return new Response(
    `<Response><Errors><Error><Code>${code}</Code><Message>${escape(message)}</Message></Error></Errors><RequestID>fake</RequestID></Response>`,
    { status, headers: { "content-type": "text/xml" } },
  );
}

// a retiring instance keeps its type and zone but no network fields, as EC2 describes it
function instanceXml(instance: Instance): string {
  const state = `<instanceState><name>${instance.state}</name></instanceState>`;
  const spot = instance.spotRequestId === null ? "" : `<spotInstanceRequestId>${instance.spotRequestId}</spotInstanceRequestId>`;
  const placement =
    `<instanceType>${instance.instanceType}</instanceType>` + `<placement><availabilityZone>${instance.zone}</availabilityZone></placement>`;
  if (instance.state === "shutting-down" || instance.state === "terminated") {
    return `<item><instanceId>${instance.id}</instanceId>${state}${placement}${spot}${tagSet(instance.tags)}</item>`;
  }
  return (
    `<item><instanceId>${instance.id}</instanceId><imageId>${instance.imageId}</imageId>${state}${placement}` +
    `<subnetId>${instance.subnetId}</subnetId><groupSet><item><groupId>sg-0123456789abcdef0</groupId></item></groupSet>` +
    `<instanceLifecycle>spot</instanceLifecycle>${spot}<metadataOptions><httpTokens>${instance.httpTokens}</httpTokens></metadataOptions>` +
    `${tagSet(instance.tags)}</item>`
  );
}

function describeResponse(instances: Instance[]): Response {
  const items = instances.map(instanceXml).join("");
  return xml("DescribeInstancesResponse", `<reservationSet><item><instancesSet>${items}</instancesSet></item></reservationSet>`);
}

// the tags cloudlease writes on a machine's instance, its root volume and its fleet
export function instanceTags(owner: string, generation: number, untilSeconds?: number, prefix = "clm"): Tag[] {
  const tags: Tag[] = [
    { key: `${prefix}-managed`, value: "true" },
    { key: `${prefix}-owner`, value: owner },
    { key: `${prefix}-gen`, value: String(generation) },
    { key: `${prefix}-kind`, value: "instance" },
  ];
  if (untilSeconds !== undefined) {
    tags.push({ key: `${prefix}-until`, value: String(untilSeconds) });
  }
  return tags;
}
