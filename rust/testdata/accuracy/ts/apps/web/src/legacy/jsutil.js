/**
 * @param {number} n
 * @returns {number}
 */
export function jsDouble(n) { return n * 2; }

export function jsQuadruple(n) {
  return jsDouble(jsDouble(n));
}

export class JsCounter {
  constructor(initial) {
    this.count = initial;
  }

  increment() {
    this.count += 1;
    return this.count;
  }

  step() {
    return this.increment();
  }
}

export function runJsCounter(start) {
  const counter = new JsCounter(start);
  return counter.step();
}

