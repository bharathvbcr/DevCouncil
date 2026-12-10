import { jsDouble } from './jsutil.js';

export class JsCalc {
  scale(n) {
    return jsDouble(n);
  }
}

export class JsRunner {
  constructor() {
    this.calc = new JsCalc();
  }

  run(n) {
    return this.calc.scale(n);
  }
}

export function runJsPipeline(n) {
  const runner = new JsRunner();
  return runner.run(n);
}
