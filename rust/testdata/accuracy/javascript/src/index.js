import { add } from './math.js';
import { DataStore } from './store.js';

export function runApp(key) {
  const total = add(1, 2);
  const store = new DataStore();
  return store.fetch(`${key}:${total}`);
}
