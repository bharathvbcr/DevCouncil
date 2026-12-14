export class DataStore {
  fetch(key) {
    return this.normalize(key);
  }

  normalize(key) {
    return key.trim();
  }
}

function deadStoreHelper() {
  return null;
}
