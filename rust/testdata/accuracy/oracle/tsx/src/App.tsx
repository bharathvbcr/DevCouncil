function helper(n: number): number {
  return n + 1;
}

function deadComponentHelper(): number {
  return 0;
}

export function App() {
  const v = helper(41);
  return <div>{v}</div>;
}
