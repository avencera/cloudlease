// A stateful fake of the DigitalOcean v2 droplet endpoints and the ntfy topic the machines
// Worker calls, served over real HTTPS so a `wrangler dev` Worker can reach it: the
// DigitalOcean adapter takes only an HTTPS base URL, so the driver makes a throwaway
// certificate and has workerd trust it through NODE_EXTRA_CA_CERTS
//
// It runs in the smoke driver's own process, so its droplets outlive every restart of the
// Worker and the driver can read what the Worker did without going through the Worker

import { createServer } from "node:https";

/**
 * @typedef {object} Droplet
 * @property {number} id
 * @property {string} name
 * @property {string[]} tags
 * @property {string} userData
 * @property {boolean} deleted
 */

/**
 * @typedef {object} Call
 * @property {"POST" | "GET" | "DELETE"} method
 * @property {string} path
 * @property {number} at
 */

/** The fake, started on an ephemeral loopback port */
export class FakeProvider {
  /** @param {{ key: string, cert: string }} tls the certificate for 127.0.0.1 */
  constructor(tls) {
    this.tls = tls;
  }

  /** @type {Map<number, Droplet>} */
  droplets = new Map();
  /** @type {Call[]} */
  calls = [];
  /** @type {Array<{ title: string, priority: string, body: string }>} */
  alerts = [];
  #nextId = 7_000;
  /** @type {import("node:https").Server | null} */
  #server = null;

  /**
   * Starts listening and returns the origin, such as `https://127.0.0.1:41234`
   * @returns {Promise<string>}
   */
  async start() {
    const server = createServer(this.tls, (request, response) => {
      this.#handle(request, response).catch((error) => {
        response.writeHead(500, { "content-type": "application/json" });
        response.end(JSON.stringify({ id: "server_error", message: String(error) }));
      });
    });
    this.#server = server;
    await new Promise((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, "127.0.0.1", () => resolve(undefined));
    });
    const address = server.address();
    if (address === null || typeof address === "string") {
      throw new Error("the fake provider has no TCP address");
    }
    return `https://127.0.0.1:${address.port}`;
  }

  /** @returns {Promise<void>} */
  async stop() {
    const server = this.#server;
    this.#server = null;
    if (server === null) {
      return;
    }
    server.closeAllConnections();
    await new Promise((resolve) => server.close(() => resolve(undefined)));
  }

  /**
   * Adds a droplet the Worker never created, such as an orphan the sweep should delete
   * @param {string} name
   * @param {string[]} tags
   * @returns {Droplet}
   */
  addDroplet(name, tags) {
    const droplet = { id: this.#nextId++, name, tags, userData: "", deleted: false };
    this.droplets.set(droplet.id, droplet);
    return droplet;
  }

  /**
   * Every create the Worker sent for a hostname
   * @param {string} name
   * @returns {Call[]}
   */
  createsOf(name) {
    return this.calls.filter((call) => call.method === "POST" && call.path === `droplets#${name}`);
  }

  /**
   * Every delete the Worker sent for a droplet
   * @param {number} id
   * @returns {Call[]}
   */
  deletesOf(id) {
    return this.calls.filter((call) => call.method === "DELETE" && call.path === `droplets/${id}`);
  }

  /**
   * @param {string} name
   * @returns {Droplet | undefined}
   */
  dropletNamed(name) {
    return [...this.droplets.values()].find((droplet) => droplet.name === name);
  }

  /**
   * @param {import("node:http").IncomingMessage} request
   * @param {import("node:http").ServerResponse} response
   */
  async #handle(request, response) {
    const url = new URL(request.url ?? "/", "http://fake");
    const method = request.method ?? "GET";
    const body = await readBody(request);

    if (url.pathname.startsWith("/ntfy/")) {
      this.alerts.push({
        title: String(request.headers.title ?? ""),
        priority: String(request.headers.priority ?? ""),
        body,
      });
      return json(response, 200, { id: "fake" });
    }

    const path = url.pathname.replace(/^\/v2\//, "");
    const [collection, id] = path.split("/");
    if (collection !== "droplets") {
      return json(response, 500, { id: "server_error", message: `unexpected call ${method} ${path}` });
    }

    if (method === "POST" && id === undefined) {
      const create = parseCreate(body);
      this.calls.push({ method, path: `droplets#${create.name}`, at: Date.now() });
      const droplet = {
        id: this.#nextId++,
        name: create.name,
        tags: create.tags,
        userData: create.userData,
        deleted: false,
      };
      this.droplets.set(droplet.id, droplet);
      return json(response, 202, { droplet: dropletJson(droplet) });
    }
    if (method === "GET" && id === undefined) {
      this.calls.push({ method, path: "droplets", at: Date.now() });
      const tag = url.searchParams.get("tag_name");
      const droplets = [...this.droplets.values()]
        .filter((droplet) => !droplet.deleted && (tag === null || droplet.tags.includes(tag)))
        .map(dropletJson);
      return json(response, 200, { droplets, links: {}, meta: { total: droplets.length } });
    }
    if (method === "GET" && id !== undefined) {
      this.calls.push({ method, path, at: Date.now() });
      const droplet = this.droplets.get(Number(id));
      return droplet === undefined || droplet.deleted
        ? notFound(response)
        : json(response, 200, { droplet: dropletJson(droplet) });
    }
    if (method === "DELETE" && id !== undefined) {
      this.calls.push({ method, path, at: Date.now() });
      const droplet = this.droplets.get(Number(id));
      if (droplet === undefined || droplet.deleted) {
        return notFound(response);
      }
      // a deleted droplet stays in the map, so the driver can still read its user data
      droplet.deleted = true;
      response.writeHead(204);
      response.end();
      return;
    }
    return json(response, 500, { id: "server_error", message: `unexpected call ${method} ${path}` });
  }
}

/**
 * @param {string} body
 * @returns {{ name: string, tags: string[], userData: string }}
 */
function parseCreate(body) {
  const value = JSON.parse(body);
  if (typeof value?.name !== "string" || !Array.isArray(value.tags)) {
    throw new Error("a droplet create needs a name and tags");
  }
  return {
    name: value.name,
    tags: value.tags.map(String),
    userData: typeof value.user_data === "string" ? value.user_data : "",
  };
}

/** @param {Droplet} droplet */
function dropletJson(droplet) {
  return { id: droplet.id, name: droplet.name, status: "active", tags: droplet.tags };
}

/**
 * @param {import("node:http").ServerResponse} response
 * @param {number} status
 * @param {unknown} value
 */
function json(response, status, value) {
  response.writeHead(status, { "content-type": "application/json" });
  response.end(JSON.stringify(value));
}

/** @param {import("node:http").ServerResponse} response */
function notFound(response) {
  json(response, 404, { id: "not_found", message: "The resource you were accessing could not be found." });
}

/**
 * @param {import("node:http").IncomingMessage} request
 * @returns {Promise<string>}
 */
async function readBody(request) {
  const chunks = [];
  for await (const chunk of request) {
    chunks.push(chunk);
  }
  return Buffer.concat(chunks).toString("utf8");
}
