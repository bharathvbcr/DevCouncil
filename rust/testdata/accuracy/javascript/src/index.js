import { doubleValue, formatValue } from "./math.js";
import { Service } from "./service.js";

function localStep(n) {
  return doubleValue(n) + 1;
}

function unusedLocalHelper(n) {
  return n - 1;
}

export function runApp(input) {
  const svc = new Service();
  const base = localStep(input);
  const computed = svc.compute(base);
  return formatValue(computed);
}
