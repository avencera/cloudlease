// the machines Worker with a valid GCP key whose project disagrees with gcp_launch.project,
// so health answers 503 with gcp: false and GCP runs are refused before any API call
import {
  AWS_BINDINGS,
  GCP_BINDINGS,
  LATITUDE_BINDINGS,
  machinesConfig,
  makeGcpKeyJson,
  PHOENIXNAP_BINDINGS,
  sha256,
} from "./vitest.machines.shared";

export default machinesConfig(["apps/machines/test/**/*.pin.test.ts"], {
  ...PHOENIXNAP_BINDINGS,
  ...LATITUDE_BINDINGS,
  ...AWS_BINDINGS,
  ...GCP_BINDINGS,
  GCP_PROJECT: "other-gcp-project",
  GCP_SERVICE_ACCOUNT_EMAIL: "cloudlease-worker@other-gcp-project.iam.gserviceaccount.com",
  GCP_SERVICE_ACCOUNT_KEY: makeGcpKeyJson(
    "other-gcp-project",
    "cloudlease-worker@other-gcp-project.iam.gserviceaccount.com",
  ),
  OPERATOR_TOKEN_SHA256: sha256("operator-test"),
});
