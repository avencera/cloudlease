import {
  AWS_BINDINGS,
  GCP_BINDINGS,
  LATITUDE_BINDINGS,
  machinesConfig,
  PHOENIXNAP_BINDINGS,
  sha256,
} from "./vitest.machines.shared";

export default machinesConfig(["apps/machines/test/**/*.worker.test.ts"], {
  ...PHOENIXNAP_BINDINGS,
  ...LATITUDE_BINDINGS,
  ...AWS_BINDINGS,
  ...GCP_BINDINGS,
  // the operator token "operator-test", the bearer of the spend report
  OPERATOR_TOKEN_SHA256: sha256("operator-test"),
});
