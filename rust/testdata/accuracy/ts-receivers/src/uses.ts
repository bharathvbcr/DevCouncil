import { Dial, Rec, Repo } from "./model";

export function indexElement(repo: Repo): boolean {
  return repo.recs[0]!.touch();
}

export function localIndex(recs: Rec[]): boolean {
  const rec = recs[0]!;
  return rec.touch();
}

export function mapValue(byId: Map<string, Rec>): boolean {
  return byId.get("a")!.touch();
}

export function inlineObject(opts: { rec: Rec }): boolean {
  return opts.rec.touch();
}

export function optionalResult(repo: Repo): boolean {
  const rec = repo.find("a");
  return rec ? rec.touch() : false;
}

export function headOwn(): boolean {
  return Dial.make().touch();
}

export function headOther(): boolean {
  return Dial.rec().touch();
}

export function headExternal(): string {
  return Dial.label().trim();
}
