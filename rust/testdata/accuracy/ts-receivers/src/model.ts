export class Rec {
  touch(): boolean { return true; }
  trim(): string { return ""; }
}

/** Same method names as Rec, unrelated. */
export class Tile {
  touch(): boolean { return false; }
}

export class Repo {
  recs: Rec[] = [];
  byId = new Map<string, Rec>();
  all(): Rec[] { return this.recs; }
  find(id: string): Rec | undefined { return this.byId.get(id); }
}

export class Dial {
  static make(): Dial { return new Dial(); }
  static rec(): Rec { return new Rec(); }
  static label(): string { return ""; }
  touch(): boolean { return false; }
  trim(): string { return "dial"; }
}
