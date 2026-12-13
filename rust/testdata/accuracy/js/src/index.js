function usedHelper() {
  return 1;
}

function deadPrivate() {
  return 2;
}

export function exportedUnused() {
  return 3;
}

usedHelper();
