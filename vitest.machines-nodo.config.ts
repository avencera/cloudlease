// the same Worker with AWS credentials but broken DigitalOcean settings (an empty token), so
// AWS leases and the sweep must not depend on DigitalOcean
import { AWS_BINDINGS, machinesConfig } from "./vitest.machines.shared";

export default machinesConfig(["apps/machines/test/**/*.nodo.test.ts"], {
  ...AWS_BINDINGS,
  DIGITALOCEAN_TOKEN: "",
});
