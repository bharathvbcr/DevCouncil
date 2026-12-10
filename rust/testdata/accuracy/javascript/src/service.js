import { doubleValue } from "./math.js";

export class Service {
  compute(n) {
    const base = doubleValue(n);
    return this.refine(base);
  }

  refine(x) {
    return x + 2;
  }
}
