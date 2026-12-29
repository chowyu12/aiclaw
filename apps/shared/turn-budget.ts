export type TurnBudget = Partial<Record<"tokens" | "seconds" | "costUsd" | "usdPerMillion", number>>;

const key = "aiclaw.turn-budget.v1";

export function validBudget(b: TurnBudget): boolean {
  return !!b && typeof b === "object" && !Array.isArray(b)
    && Object.keys(b).every(field => ["tokens", "seconds", "costUsd", "usdPerMillion"].includes(field))
    && Object.values(b).every(n => Number.isFinite(n) && n > 0)
    && (b.tokens == null || Number.isSafeInteger(b.tokens))
    && (b.seconds == null || (Number.isSafeInteger(b.seconds) && b.seconds <= 31536000))
    && (("costUsd" in b) === ("usdPerMillion" in b));
}

export function readTurnBudget(): TurnBudget {
  try {
    const raw = window.localStorage?.getItem(key);
    if (raw) {
      const budget = JSON.parse(raw);
      if (validBudget(budget)) return budget;
    }
  } catch {
    // Some hosts disable web storage. The default is no per-message budget.
  }
  return {};
}

export function saveTurnBudget(b: TurnBudget) {
  if (!validBudget(b)) throw new Error("Invalid budget");
  window.localStorage.setItem(key, JSON.stringify(b));
}
