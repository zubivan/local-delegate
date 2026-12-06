// ldg's pi extension: the two safety limits Claude Code's worker has and pi lacks.
// Written into pi's private home and loaded with `-e` by ldg (src/harness.rs); settings come from the environment.
//   LDG_BASH_TIMEOUT  default timeout (s) for bash calls that don't set one. pi has none, so a hanging test
//                     blocked the worker until the task's wall-clock limit (900 s).
//   LDG_MAX_TURNS     after this many turns, tool calls are refused and the agent stops (pi has no --max-turns).
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

export default function (pi: ExtensionAPI) {
  const bashTimeout = Number(process.env.LDG_BASH_TIMEOUT ?? "120");
  const maxTurns = Number(process.env.LDG_MAX_TURNS ?? "0");
  let turns = 0;

  pi.on("turn_start", async () => {
    turns++;
  });

  pi.on("tool_call", async (event) => {
    if (maxTurns > 0 && turns > maxTurns) {
      return { block: true, terminate: true,
               reason: `turn limit (${maxTurns}) reached: stop and report what is done and what is left` };
    }
    const input = event.input as { timeout?: number };
    if (event.toolName === "bash" && bashTimeout > 0 && input.timeout === undefined) {
      input.timeout = bashTimeout;
    }
  });
}
