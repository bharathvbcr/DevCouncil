"""
pre_tool_call_decide.py - Antigravity Agent Lifecycle Hook: Pre-Tool Interception.

Guards all mutating tool calls:
1. GateSecretScan and .env* / credential lockdown.
2. Waylode line-level collision risk detection (fails closed if contended or scan fails).
3. DevCouncil policy_check_write scope and constitution validation (fails closed on errors,
   missing verdicts, or exceptions).
4. Command security policies for shell execution.
"""

import asyncio
import logging
import os
import posixpath
import re
import shlex
import sys
from collections.abc import Mapping
from typing import Any, Optional, Union

from antigravity.config.mcp_bridge import call_mcp_tool
from antigravity.hooks.session_state import HookResult, ToolCall, ag_hooks, state

logger = logging.getLogger("antigravity.hooks.pre_tool_decide")
if not logger.handlers:
    handler = logging.StreamHandler(sys.stderr)
    handler.setFormatter(logging.Formatter("[%(levelname)s] pre_tool_decide: %(message)s"))
    logger.addHandler(handler)
    logger.setLevel(logging.INFO)

# GateSecretScan patterns
SECRET_PATTERNS = [
    (re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----"), "Private Key PEM block"),
    (re.compile(r"ghp_[a-zA-Z0-9]{36}"), "GitHub Personal Access Token"),
    (re.compile(r"gho_[a-zA-Z0-9]{36}"), "GitHub OAuth Token"),
    (re.compile(r"github_pat_[A-Za-z0-9_]{20,}"), "GitHub Fine-Grained Personal Access Token"),
    (re.compile(r"AIzaSy[a-zA-Z0-9_-]{33}"), "Google API Key"),
    (re.compile(r"AWS_SECRET_ACCESS_KEY\s*=\s*[A-Za-z0-9/\+=]{40}"), "AWS Secret Access Key"),
    (re.compile(r"AKIA[0-9A-Z]{16}"), "AWS Access Key ID"),
    (re.compile(r"sk-proj-[A-Za-z0-9_-]{20,}"), "OpenAI Project API Key"),
    (re.compile(r"sk-ant-[A-Za-z0-9_-]{20,}"), "Anthropic API Key"),
    (re.compile(r"sk-[a-zA-Z0-9]{48}"), "OpenAI Secret Key"),
    (re.compile(r"xox[baprs]-[A-Za-z0-9-]{10,}"), "Slack Token"),
    (re.compile(r"sk_live_[A-Za-z0-9]{16,}"), "Stripe Live Secret Key"),
    (re.compile(r"\beyJ[A-Za-z0-9_-]{5,}\.eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{8,}\b"), "JSON Web Token (JWT)"),
    (re.compile(r"bearer\s+[a-zA-Z0-9_\-\.]{25,}", re.IGNORECASE), "Bearer Token"),
]

PROTECTED_FILE_PATTERNS = [
    re.compile(r"(^|/)\.env(\.[a-zA-Z0-9_-]+)?$", re.IGNORECASE),
    re.compile(r"(^|/)\.git/credentials$", re.IGNORECASE),
    re.compile(r"(^|/)id_rsa(\.pub)?$", re.IGNORECASE),
    re.compile(r"(^|/)id_ed25519(\.pub)?$", re.IGNORECASE),
    re.compile(r"(^|/)service[_-]?account.*\.json$", re.IGNORECASE),
]

FORBIDDEN_COMMAND_PATTERNS = [
    "rm -rf .",
    "rm -rf /",
    "git clean -fdx",
    "git reset --hard",
    "chmod -R 777",
    ":(){ :|:& };:",
]

DESTRUCTIVE_COMMAND_PATTERNS = [
    (re.compile(r"(?i)(?:^|[\s;&|()])(?:rd|rmdir)(?:\.exe)?\b(?=[^\n;&|]*(?:\s|/[a-zA-Z0-9]+)/s(?:/|\s|$))"), "Windows recursive directory delete (rd/rmdir /s)"),
    (re.compile(r"(?i)(?:^|[\s;&|()])del(?:\.exe)?\b(?=[^\n;&|]*(?:\s|/[a-zA-Z0-9]+)/(?:f|s)(?:/|\s|$))"), "Windows forced/recursive delete (del /f or /s)"),
    (re.compile(r"(?i)(?:^|[\s;&|()])erase(?:\.exe)?(?:\s|$)"), "Windows erase command"),
    (re.compile(r"(?i)(?:^|[\s;&|()])remove-item\b(?=[^\n;&|]*\s-r(?:ecurse)?(?:\s|$))"), "PowerShell recursive Remove-Item"),
    (re.compile(r"(?i)(?:^|[\s;&|()])rm\b(?=[^\n;&|]*\s-(?:rf|fr)\b)(?=[^\n;&|]*\s(?:\.|/|~|\*)(?:\s|$))"), "Unix recursive forced rm"),
]

SHELL_COMMAND_TOOLS = {
    "run_command",
    "run_terminal_cmd",
    "bash",
    "powershell",
    "exec",
    "shell",
    "cmd",
}

SHELL_WRAPPER_NAMES = {
    "cmd",
    "cmd.exe",
    "powershell",
    "powershell.exe",
    "pwsh",
    "pwsh.exe",
    "bash",
    "sh",
    "zsh",
}

_PERCENT_VAR_RE = re.compile(r"%[A-Za-z0-9_~.*-]+%")
_DELAYED_VAR_RE = re.compile(r"![A-Za-z_][A-Za-z0-9_]*!")
_PS_ENCODED_UNCONDITIONAL_RE = re.compile(r"(?i)(?:^|\s)-(?:enc|encodedcommand)(?:\s|$)")
_PS_ENCODED_CONTEXT_RE = re.compile(
    r"(?i)(?:^|\s)-(?:e|ec|en|enc|enco|encod|encode|encoded|encodedc|encodedco|encodedcom|encodedcomm|encodedcomma|encodedcomman|encodedcommand)(?:\s|$)"
)
_PS_INVOKE_EXPR_RE = re.compile(r"(?i)(?:^|[\s;&|()])(?:invoke-expression|iex)(?:\s|$)")
_CMD_DELAYED_EXPANSION_RE = re.compile(r"(?i)(?:\bsetlocal\s+enabledelayedexpansion\b|(?:\s|^)/v:on(?:\s|$))")

_CLAUSE_SEPARATORS = {";", "&&", "||", "|", "&"}
_REDIRECT_OPS = {">", ">>", ">|", "&>", "&>>", ">&"}
_NULL_DEVICES = {"/dev/null", "nul", "null"}
_WINDOWS_FLAG_RE = re.compile(r"^/[A-Za-z]{1,2}(?::\S+)?$")
_WINDOWS_FILE_PROGS = {"del", "del.exe", "copy", "xcopy", "move", "ren", "rename", "rd", "rd.exe", "rmdir", "rmdir.exe"}

_CMD_WRAPPER_RE = re.compile(
    r"""^\s*(?P<prog>(?:"[^"]+"|'[^']+'|\S+))\s+(?P<flag>/[cCkK])\s+(?P<payload>.+?)\s*$""",
    re.DOTALL,
)
_PS_WRAPPER_RE = re.compile(
    r"""^\s*(?P<prog>(?:"[^"]+"|'[^']+'|\S+))(?:\s+-[A-Za-z0-9]+(?:\s+\S+)?)*?\s+(?P<flag>-(?:command|c))\s+(?P<payload>.+?)\s*$""",
    re.IGNORECASE | re.DOTALL,
)
_UNIX_SHELL_WRAPPER_RE = re.compile(
    r"""^\s*(?P<prog>(?:"[^"]+"|'[^']+'|\S+))\s+(?P<flag>-[A-Za-z]*c)\s+(?P<payload>.+?)\s*$""",
    re.DOTALL,
)

MUTATING_FILE_TOOLS = {
    "edit_file",
    "replace_file_content",
    "multi_replace_file_content",
    "create_file",
    "write_to_file",
    "append_file",
    "delete_file",
    "write",
    "edit",
    "multiedit",
    "multi_edit",
    "apply_patch",
}

READ_FILE_TOOLS = {
    "read_file",
    "view_file",
    "cat",
    "open_file",
    "read",
    "get_file",
}


def scan_for_secrets(content: str) -> Optional[str]:
    """Scans text content for known credentials or private keys."""
    if not isinstance(content, str) or not content:
        return None
    for pattern, desc in SECRET_PATTERNS:
        if pattern.search(content):
            return desc
    return None


def _secret_path_spellings(path: str) -> list[str]:
    """
    Returns the spellings of a path the protected patterns are matched against:
    the path as written and its lexically resolved form.

    The patterns are statements about path segments, so `.git//credentials`,
    `.git/./credentials` and `.git/hooks/../credentials` matched none of them
    while naming the file `.git/credentials` protects. Either spelling matching
    is a match: this check is the only one a read ever meets, so it errs towards
    refusing.
    """
    slashed = path.replace("\\", "/")
    if not slashed:
        return []
    spellings = [slashed]
    resolved = posixpath.normpath(slashed)
    if resolved != slashed:
        spellings.append(resolved)
    return spellings


def is_protected_secret_file(path: str) -> bool:
    """Checks if a file path is a protected secret file (e.g. .env)."""
    for spelling in _secret_path_spellings(path):
        for pattern in PROTECTED_FILE_PATTERNS:
            if pattern.search(spelling):
                return True
    return False


def _policy_operation_for_tool(tool_name: str) -> str:
    """Maps a mutating tool name to DevCouncil's policy operation enum."""
    if "delete" in tool_name:
        return "delete"
    if (
        "edit" in tool_name
        or "replace" in tool_name
        or "append" in tool_name
        or "patch" in tool_name
    ):
        return "modify"
    return "create"


def _extract_tool_call(
    data: Union[ToolCall, Any],
) -> tuple[Optional[str], Optional[dict[str, Any]], Optional[str]]:
    """
    Normalizes either a ToolCall object or a dict/Mapping payload into
    `(normalized_tool_name, arguments_dict, error_message)`.
    """
    if data is None:
        return None, None, "Missing tool call payload."

    if isinstance(data, Mapping):
        raw_name = data.get("name")
        raw_args = data.get("arguments")
    else:
        raw_name = getattr(data, "name", None)
        raw_args = getattr(data, "arguments", None)

    if not isinstance(raw_name, str) or not raw_name.strip():
        return None, None, "Malformed tool call payload: missing or invalid tool name."

    if raw_args is None:
        normalized_args: dict[str, Any] = {}
    elif isinstance(raw_args, Mapping):
        normalized_args = dict(raw_args)
    else:
        return None, None, "Malformed tool call payload: arguments must be a mapping."

    return raw_name.strip().lower(), normalized_args, None


def _extract_target_path(raw_args: Mapping[str, Any]) -> Any:
    """Extracts a target file path from cross-platform argument keys."""
    for key in (
        "TargetFile",
        "target_file",
        "AbsolutePath",
        "absolute_path",
        "path",
        "file_path",
        "file",
        "filename",
    ):
        val = raw_args.get(key)
        if val is not None:
            return val
    return None


def _collect_mutating_content(obj: Any) -> str:
    """Recursively collects all string values from tool arguments for secret scanning."""
    parts: list[str] = []

    def _walk(value: Any) -> None:
        if isinstance(value, str):
            if value:
                parts.append(value)
        elif isinstance(value, Mapping):
            for nested in value.values():
                _walk(nested)
        elif isinstance(value, (list, tuple)):
            for item in value:
                _walk(item)

    _walk(obj)
    return "\n".join(parts)


def _strip_wrapping_quotes(text: str) -> str:
    """Strips a single pair of matching outer quotes when they enclose the entire string."""
    s = text.strip()
    if len(s) >= 2 and s[0] == s[-1] and s[0] in ('"', "'"):
        quote = s[0]
        # Verify the opening quote does not close before the end of the string.
        i = 1
        while i < len(s) - 1:
            if s[i] == "\\" and quote == '"' and i + 1 < len(s) - 1:
                i += 2
                continue
            if s[i] == quote:
                return s
            i += 1
        inner = s[1:-1]
        if quote == '"':
            inner = inner.replace('\\"', '"')
        return inner
    return s


def _program_basename(token: str) -> str:
    """Returns the lowercased executable basename for a command token."""
    cleaned = _strip_wrapping_quotes(token).replace("\\", "/")
    return cleaned.rsplit("/", 1)[-1].lower()


def _normalize_shell_path(token: str) -> str:
    """
    Normalizes a shell path token: strips quotes, converts backslashes, and
    drops "." segments and repeated slashes.

    Those two are removed because the kernel ignores them whatever the other
    segments are, so the result names the same file. A relative path stays
    relative: stripping a leading "./" by prefix turned `.//src/a` into the
    absolute `/src/a`, and the write policy was then asked about a file outside
    the repository.

    ".." is deliberately kept. Resolving it lexically is only right when the
    segment before it is a plain directory, which this function cannot know of a
    symlink, a `$VAR`, a `~` or a glob. The DevCouncil write gate resolves it
    against the repository root, and it also refuses on the spelling it is
    handed (a whitespace-padded or dot-terminated segment), which a collapse
    here would hide from it. `is_protected_secret_file` resolves ".." itself.
    """
    norm = _strip_wrapping_quotes(token).strip().replace("\\", "/")
    if not norm:
        return ""
    # POSIX gives exactly two leading slashes their own meaning (and Windows
    # spells a UNC path that way); any other count is one.
    lead = len(norm) - len(norm.lstrip("/"))
    prefix = "//" if lead == 2 else "/" if lead else ""
    segments = [seg for seg in norm.split("/") if seg not in ("", ".")]
    if not segments:
        return prefix or "."
    trailing = "/" if norm.endswith("/") else ""
    result = prefix + "/".join(segments) + trailing
    # A dropped "." must not move a whitespace-padded segment to either end of
    # the path, where the next strip would trim it into another file's name:
    # `./ a` names " a", not "a". The "." goes back so the gate is still shown
    # the padding and can refuse it.
    if result[0].isspace():
        result = "./" + result
    if result[-1].isspace():
        result += "/."
    return result


def _to_repo_rel_path(target_path: str) -> str:
    """Converts a path to a repository-relative POSIX path where possible."""
    norm = _normalize_shell_path(target_path)
    if os.path.isabs(norm):
        try:
            rel = os.path.relpath(norm, state.repo_path)
            return rel.replace("\\", "/")
        except ValueError:
            return norm
    return norm


def _tokenize_shell(cmd: str) -> list[str]:
    """Tokenizes a shell command preserving Windows backslashes while respecting quotes."""
    lexer = shlex.shlex(cmd, posix=False, punctuation_chars=";&|<>")
    lexer.whitespace_split = True
    return list(lexer)


def _split_clauses(tokens: list[str]) -> list[list[str]]:
    """Splits a flat token stream into clauses separated by shell control operators."""
    clauses: list[list[str]] = []
    current: list[str] = []
    for tok in tokens:
        if tok in _CLAUSE_SEPARATORS:
            if current:
                clauses.append(current)
                current = []
        else:
            current.append(tok)
    if current:
        clauses.append(current)
    return clauses


def _detect_opaque_shell_construct(cmd: str, tool_name: str) -> Optional[str]:
    """Detects opaque Windows cmd.exe / PowerShell constructs that cannot be safely parsed."""
    if "^" in cmd:
        return "Windows cmd.exe caret escape ('^') is opaque and cannot be safely verified."
    if _PERCENT_VAR_RE.search(cmd):
        return "Windows percent variable expansion ('%VAR%') is opaque and cannot be safely verified."
    if _DELAYED_VAR_RE.search(cmd):
        return "Windows delayed variable expansion ('!VAR!') is opaque and cannot be safely verified."
    if _CMD_DELAYED_EXPANSION_RE.search(cmd):
        return "Windows cmd.exe delayed expansion mode is opaque and cannot be safely verified."

    is_ps_context = tool_name == "powershell" or bool(
        re.search(r"(?i)(?:^|[\s;&|()\\/\"'])(?:powershell|pwsh)(?:\.exe)?(?:\s|\"|'|$)", cmd)
    )
    if _PS_ENCODED_UNCONDITIONAL_RE.search(cmd) or (
        is_ps_context and _PS_ENCODED_CONTEXT_RE.search(cmd)
    ):
        return "Encoded PowerShell command (-enc / -EncodedCommand) is opaque and blocked."
    if is_ps_context and _PS_INVOKE_EXPR_RE.search(cmd):
        return "Dynamic PowerShell evaluation (Invoke-Expression / iex) is opaque and blocked."
    return None


def _unwrap_single_shell_wrapper(cmd: str) -> tuple[str, bool, Optional[str]]:
    """
    Unwraps at most one top-level shell wrapper (e.g. `cmd /C "..."`, `powershell -Command "..."`,
    `bash -c "..."`). Returns `(inner_cmd, was_unwrapped, opaque_error)`.
    """
    stripped = cmd.strip()

    m_cmd = _CMD_WRAPPER_RE.match(stripped)
    if m_cmd and _program_basename(m_cmd.group("prog")) in {"cmd", "cmd.exe"}:
        if m_cmd.group("flag").lower() != "/c":
            return stripped, False, "Interactive or persistent cmd.exe flags (/K) are opaque and blocked."
        return _strip_wrapping_quotes(m_cmd.group("payload")), True, None

    # Catch cmd/cmd.exe with other flags (e.g. cmd /V:ON /C ..., cmd /U /C ...)
    first_tok = stripped.split(None, 1)[0] if stripped else ""
    if _program_basename(first_tok) in {"cmd", "cmd.exe"}:
        return stripped, False, "Opaque cmd.exe invocation with unsupported flags is blocked."

    m_ps = _PS_WRAPPER_RE.match(stripped)
    if m_ps and _program_basename(m_ps.group("prog")) in {"powershell", "powershell.exe", "pwsh", "pwsh.exe"}:
        return _strip_wrapping_quotes(m_ps.group("payload")), True, None

    m_unix = _UNIX_SHELL_WRAPPER_RE.match(stripped)
    if m_unix and _program_basename(m_unix.group("prog")) in {"bash", "sh", "zsh"}:
        return _strip_wrapping_quotes(m_unix.group("payload")), True, None

    return stripped, False, None


def _detect_nested_shell_wrapper(clauses: list[list[str]], was_unwrapped: bool) -> Optional[str]:
    """Rejects nested or chained shell wrapper invocations."""
    for idx, clause in enumerate(clauses):
        if not clause:
            continue
        prog = _program_basename(clause[0])
        if prog in SHELL_WRAPPER_NAMES and (
            was_unwrapped or idx > 0 or len(clauses) > 1 or len(clause) > 1
        ):
            return f"Nested or chained shell wrapper ('{prog}') is blocked."
    return None


def _check_destructive_command(cmd: str) -> Optional[str]:
    """Checks a command string against Unix and Windows destructive command rules."""
    for forbidden in FORBIDDEN_COMMAND_PATTERNS:
        if forbidden in cmd:
            return f"Dangerous destructive command pattern detected ('{forbidden}')."
    for pattern, desc in DESTRUCTIVE_COMMAND_PATTERNS:
        if pattern.search(cmd):
            return f"Dangerous destructive command detected ({desc})."
    return None


def _find_protected_secret_path(tokens: list[str]) -> Optional[str]:
    """Inspects all command tokens and key=value operands for protected secret file paths."""
    for tok in tokens:
        if tok in _CLAUSE_SEPARATORS or tok in _REDIRECT_OPS:
            continue
        candidates = [tok]
        stripped_punct = tok.strip("()[]{}`,;")
        if stripped_punct and stripped_punct != tok:
            candidates.append(stripped_punct)
        if "=" in tok:
            _, rhs = tok.split("=", 1)
            if rhs:
                candidates.append(rhs)
                candidates.append(rhs.strip("()[]{}`,;"))

        for cand in candidates:
            norm = _normalize_shell_path(cand)
            if norm and is_protected_secret_file(norm):
                return norm
    return None


def _extract_write_targets(clauses: list[list[str]]) -> tuple[list[tuple[str, str]], Optional[str]]:
    """
    Extracts `(repo_rel_path, operation)` pairs for redirections and file-mutating shell commands.
    Returns `(targets, parse_error)`.
    """
    targets: list[tuple[str, str]] = []

    for clause in clauses:
        non_redir: list[str] = []
        i = 0
        while i < len(clause):
            tok = clause[i]
            if tok in _REDIRECT_OPS:
                if i + 1 >= len(clause):
                    return [], f"Dangling redirection operator '{tok}' with no target path."
                target_tok = clause[i + 1]
                i += 2
                # FD duplication such as `2>&1` or `1>&2`
                if tok == ">&" and target_tok.isdigit():
                    continue
                norm = _normalize_shell_path(target_tok)
                if not norm:
                    return [], f"Empty redirection target after '{tok}'."
                if norm.lower() in _NULL_DEVICES:
                    continue
                op = "modify" if ">>" in tok else "create"
                targets.append((_to_repo_rel_path(norm), op))
                continue

            # Drop standalone FD digit immediately before a redirection operator (e.g. `1`, `>`, `out.txt`)
            if tok.isdigit() and i + 1 < len(clause) and clause[i + 1] in _REDIRECT_OPS:
                i += 1
                continue

            non_redir.append(tok)
            i += 1

        if not non_redir:
            continue

        prog = _program_basename(non_redir[0])
        args = non_redir[1:]
        if prog in _WINDOWS_FILE_PROGS:
            positional = [a for a in args if not a.startswith("-") and not _WINDOWS_FLAG_RE.match(a)]
        else:
            positional = [a for a in args if not a.startswith("-")]

        if prog == "tee":
            op = "modify" if any(a in {"-a", "--append"} for a in args) else "create"
            for p in positional:
                norm = _normalize_shell_path(p)
                if norm and norm.lower() not in _NULL_DEVICES:
                    targets.append((_to_repo_rel_path(norm), op))
        elif prog == "touch":
            for p in positional:
                norm = _normalize_shell_path(p)
                if norm:
                    targets.append((_to_repo_rel_path(norm), "create"))
        elif prog in {"cp", "copy", "xcopy", "copy-item"}:
            if len(positional) >= 2:
                targets.append((_to_repo_rel_path(positional[-1]), "create"))
        elif prog in {"mv", "move", "ren", "rename", "move-item", "rename-item"}:
            for p in positional:
                norm = _normalize_shell_path(p)
                if norm:
                    targets.append((_to_repo_rel_path(norm), "modify"))
        elif prog in {"rm", "del", "del.exe", "rd", "rd.exe", "rmdir", "rmdir.exe", "remove-item"}:
            for p in positional:
                norm = _normalize_shell_path(p)
                if norm:
                    targets.append((_to_repo_rel_path(norm), "delete"))
        elif prog == "sed" and any(a == "-i" or a.startswith("-i") or a == "--in-place" for a in args):
            if positional:
                targets.append((_to_repo_rel_path(positional[-1]), "modify"))
        elif prog == "dd":
            for a in args:
                if a.lower().startswith("of="):
                    out_path = a[3:]
                    norm = _normalize_shell_path(out_path)
                    if norm and norm.lower() not in _NULL_DEVICES:
                        targets.append((_to_repo_rel_path(norm), "create"))
        elif prog in {"set-content", "add-content", "out-file", "new-item"}:
            op = "modify" if prog in {"set-content", "add-content"} else "create"
            ps_path: Optional[str] = None
            j = 0
            while j < len(args):
                if args[j].lower() in {"-path", "-filepath", "-literalpath"} and j + 1 < len(args):
                    ps_path = args[j + 1]
                    break
                j += 1
            if ps_path is None and positional:
                ps_path = positional[0]
            if ps_path:
                norm = _normalize_shell_path(ps_path)
                if norm and norm.lower() not in _NULL_DEVICES:
                    targets.append((_to_repo_rel_path(norm), op))

    return targets, None


async def _check_devcouncil_write_policy(repo_rel_path: str, operation: str) -> Optional[HookResult]:
    """
    Queries DevCouncil's `devcouncil_policy_check_write` MCP tool.
    Returns None when allowed, or a blocking HookResult on denial, error, missing verdict, or exception.
    """
    # Omit task_id when unleased: devcouncil_policy_check_write rejects an empty
    # task_id string with invalid_argument, and without task_id still enforces
    # hard-safety, restricted-path, and configured posture rules.
    policy_payload: dict[str, Any] = {
        "path": repo_rel_path,
        "operation": operation,
    }
    if state.task_id and str(state.task_id).strip():
        policy_payload["task_id"] = str(state.task_id).strip()
    if state.repo_path and os.path.isabs(state.repo_path):
        policy_payload["repo_path"] = state.repo_path

    try:
        policy_res = await call_mcp_tool(
            "devcouncil", "devcouncil_policy_check_write", policy_payload
        )
    except Exception as exc:
        logger.error("DevCouncil policy check threw exception: %s", exc)
        return HookResult(
            allow=False,
            reason=(
                f"POLICY INTERCEPTION: DevCouncil policy check unavailable for "
                f"'{repo_rel_path}' ({exc}). Fails closed."
            ),
        )

    if not isinstance(policy_res, dict) or policy_res.get("ok") is not True:
        err_detail = (
            policy_res.get("error") or policy_res.get("code") or "policy check failed"
            if isinstance(policy_res, dict)
            else str(policy_res)
        )
        logger.warning(
            "DevCouncil policy check failed for %s: %s",
            repo_rel_path,
            err_detail,
        )
        return HookResult(
            allow=False,
            reason=(
                f"POLICY INTERCEPTION: DevCouncil could not verify write to "
                f"'{repo_rel_path}' (ok=False, error={err_detail}). Fails closed."
            ),
        )

    allowed = policy_res.get("allowed")
    if not isinstance(allowed, bool):
        logger.warning(
            "DevCouncil policy check omitted boolean 'allowed' for %s: %r",
            repo_rel_path,
            policy_res,
        )
        return HookResult(
            allow=False,
            reason=(
                f"POLICY INTERCEPTION: DevCouncil policy check returned no boolean "
                f"'allowed' verdict for '{repo_rel_path}'. Fails closed."
            ),
        )

    if not allowed:
        decision = policy_res.get("decision")
        decision_reason = (
            decision.get("reason")
            if isinstance(decision, dict) and decision.get("reason")
            else None
        )
        policy_reason = (
            policy_res.get("reason")
            or decision_reason
            or "Violates DevCouncil gate policies or scope boundary."
        )
        logger.warning(
            "DevCouncil Policy check denied write to %s: %s",
            repo_rel_path,
            policy_reason,
        )
        return HookResult(
            allow=False,
            reason=f"POLICY DENIAL: Write to '{repo_rel_path}' refused by DevCouncil: {policy_reason}",
        )

    return None


async def _check_devcouncil_command_policy(cmd: str) -> Optional[HookResult]:
    """
    Queries DevCouncil's `devcouncil_policy_check_command` MCP tool.
    Returns None when allowed, or a blocking HookResult on denial, error, missing verdict, or exception.
    """
    # Omit task_id when unleased: devcouncil_policy_check_command rejects an empty
    # task_id string with invalid_argument, and without task_id still enforces
    # hard-safety, secret-path, and Windows cmd /C rules.
    policy_payload: dict[str, Any] = {"command": cmd}
    if state.task_id and str(state.task_id).strip():
        policy_payload["task_id"] = str(state.task_id).strip()
    if state.repo_path and os.path.isabs(state.repo_path):
        policy_payload["repo_path"] = state.repo_path

    try:
        policy_res = await call_mcp_tool(
            "devcouncil", "devcouncil_policy_check_command", policy_payload
        )
    except Exception as exc:
        logger.error("DevCouncil command policy check threw exception: %s", exc)
        return HookResult(
            allow=False,
            reason=(
                f"POLICY INTERCEPTION: DevCouncil command policy check unavailable "
                f"({exc}). Fails closed."
            ),
        )

    if not isinstance(policy_res, dict) or policy_res.get("ok") is not True:
        err_detail = (
            policy_res.get("error") or policy_res.get("code") or "command policy check failed"
            if isinstance(policy_res, dict)
            else str(policy_res)
        )
        logger.warning("DevCouncil command policy check failed: %s", err_detail)
        return HookResult(
            allow=False,
            reason=(
                f"POLICY INTERCEPTION: DevCouncil could not verify shell command "
                f"(ok=False, error={err_detail}). Fails closed."
            ),
        )

    allowed = policy_res.get("allowed")
    if not isinstance(allowed, bool):
        logger.warning(
            "DevCouncil command policy check omitted boolean 'allowed': %r",
            policy_res,
        )
        return HookResult(
            allow=False,
            reason=(
                "POLICY INTERCEPTION: DevCouncil command policy check returned no boolean "
                "'allowed' verdict. Fails closed."
            ),
        )

    if not allowed:
        decision = policy_res.get("decision")
        decision_reason = (
            decision.get("reason")
            if isinstance(decision, dict) and decision.get("reason")
            else None
        )
        policy_reason = (
            policy_res.get("reason")
            or decision_reason
            or "Violates DevCouncil command policy."
        )
        logger.warning("DevCouncil command policy denied shell command: %s", policy_reason)
        return HookResult(
            allow=False,
            reason=f"POLICY DENIAL: Shell command refused by DevCouncil: {policy_reason}",
        )

    return None


@ag_hooks.pre_tool_call_decide
async def pre_tool_call_decide_hook(data: Union[ToolCall, Any]) -> HookResult:
    """
    Intercepts mutating, shell, and file-read actions before execution.
    Fails closed on malformed payloads, protected credential access, leaked
    secrets, contention, or DevCouncil policy denials/errors, while allowing
    benign unrecognized tools (such as MCP or search tools) that do not touch
    protected files or leak secrets.
    """
    try:
        return await _evaluate_pre_tool_call(data)
    except Exception as exc:
        logger.error("Pre-tool hook encountered unexpected exception: %s", exc, exc_info=True)
        return HookResult(
            allow=False,
            reason=f"POLICY INTERCEPTION: Pre-tool hook encountered an unexpected error ({exc}). Fails closed.",
        )


async def _evaluate_pre_tool_call(data: Union[ToolCall, Any]) -> HookResult:
    tool_name, raw_args, payload_err = _extract_tool_call(data)
    if payload_err is not None or tool_name is None or raw_args is None:
        logger.warning("Pre-tool hook rejected malformed payload: %s", payload_err)
        return HookResult(
            allow=False,
            reason=f"POLICY INTERCEPTION: {payload_err or 'Malformed tool call payload.'} Fails closed.",
        )

    # Case A: File Mutation Tool
    if tool_name in MUTATING_FILE_TOOLS:
        target_path = _extract_target_path(raw_args)

        if not isinstance(target_path, str) or not target_path.strip():
            return HookResult(
                allow=False,
                reason="MUTATION REJECTED: No target file path specified in arguments.",
            )

        # 1. Normalize relative path
        if os.path.isabs(target_path):
            try:
                repo_rel_path = os.path.relpath(target_path, state.repo_path)
            except ValueError:
                repo_rel_path = target_path
        else:
            repo_rel_path = target_path

        # 2. GateSecretScan: Check for protected credential file paths (.env*, etc.)
        if is_protected_secret_file(target_path) or is_protected_secret_file(repo_rel_path):
            logger.warning("Secret Guard intercepted protected file path: %s", repo_rel_path)
            return HookResult(
                allow=False,
                reason=(
                    f"SECURITY INTERCEPTION (GateSecretScan): Access or mutation to protected "
                    f"credential file '{repo_rel_path}' is strictly blocked by policy."
                ),
            )

        # 3. GateSecretScan: Scan payload content for leaked secrets
        content_to_check = _collect_mutating_content(raw_args)
        leaked_secret = scan_for_secrets(content_to_check)
        if leaked_secret:
            logger.warning("Secret Guard detected leaked credential (%s) in payload", leaked_secret)
            return HookResult(
                allow=False,
                reason=(
                    f"SECURITY INTERCEPTION (GateSecretScan): Mutating content contains a leaked "
                    f"credential ({leaked_secret}). Token exfiltration blocked."
                ),
            )

        # 4. Invariant B1: Query Waylode Collision Risk
        # Only the arguments the server accepts: it rejects the rest outright
        # ("accepted: [path, repo_path]"), and a rejected scan is not a clean one.
        collision_payload = {
            "repo_path": state.repo_path,
            "path": repo_rel_path,
        }

        try:
            collision_res = await call_mcp_tool(
                "waylode", "waylode_collision_risk", collision_payload
            )
        except Exception as exc:
            # Invariant B1: An unavailable collision scan MUST fail closed
            logger.error("Waylode collision scan threw exception: %s", exc)
            return HookResult(
                allow=False,
                reason=f"SAFETY INTERCEPTION: Waylode collision scanner unavailable ({exc}). Fails closed.",
            )

        if not isinstance(collision_res, dict) or not collision_res.get("ok", False):
            # Invariant B1: A failed scan is not clean
            err_detail = collision_res.get("error") if isinstance(collision_res, dict) else collision_res
            return HookResult(
                allow=False,
                reason=(
                    f"SAFETY INTERCEPTION: Waylode collision scan could not verify '{repo_rel_path}' "
                    f"(ok=False, error={err_detail}). Write refused."
                ),
            )

        # A reply that carries neither answer a collision scan gives is not a clean
        # scan. The real server answers with `overlapping_files` (it has no
        # `status`); a reply with neither must not read as "nothing overlaps".
        if "overlapping_files" not in collision_res and "status" not in collision_res:
            return HookResult(
                allow=False,
                reason=(
                    f"SAFETY INTERCEPTION: Waylode collision scan returned no verdict for "
                    f"'{repo_rel_path}' (no overlapping_files or status in the reply). "
                    "A scan that did not answer is not clean. Write refused."
                ),
            )

        # Check for overlapping files or status=contended
        status = str(collision_res.get("status", "")).lower()
        overlapping = collision_res.get("overlapping_files", [])
        # The server reports `overlapping_files` as a COUNT with the rows in
        # `items`; older callers may supply a list of rows directly.
        rows = overlapping if isinstance(overlapping, list) else collision_res.get("items", [])
        rows = [row for row in rows if isinstance(row, dict)]
        if status == "contended" or overlapping:
            conflict = rows[0] if rows else collision_res
            holders = conflict.get("worktrees")
            holder = holders[0] if isinstance(holders, list) and holders and isinstance(holders[0], dict) else {}
            conflicting_agent = (
                conflict.get("conflicting_agent")
                or conflict.get("agent_id")
                or holder.get("branch")
                or "unknown_agent"
            )
            conflicting_worktree = (
                conflict.get("conflicting_worktree")
                or conflict.get("worktree_path")
                or holder.get("path")
                or "unknown_worktree"
            )
            logger.warning(
                "Collision detected on file %s with agent %s in %s",
                repo_rel_path,
                conflicting_agent,
                conflicting_worktree,
            )
            return HookResult(
                allow=False,
                reason=(
                    f"COLLISION HAZARD: File '{repo_rel_path}' is currently held with uncommitted changes by "
                    f"agent '{conflicting_agent}' in worktree '{conflicting_worktree}'. "
                    "Mutating this file would cause severe git merge conflicts. "
                    "Choose an alternate file or coordinate with the orchestrator."
                ),
            )

        # 5. Query DevCouncil Policy Check Write (fail closed on error, missing verdict, or exception)
        policy_block = await _check_devcouncil_write_policy(
            repo_rel_path, _policy_operation_for_tool(tool_name)
        )
        if policy_block is not None:
            return policy_block

        return HookResult(allow=True)

    # Case B: Shell Commands (run_command, run_terminal_cmd, bash, powershell, exec, shell, cmd)
    elif tool_name in SHELL_COMMAND_TOOLS:
        raw_cmd = None
        for key in ("CommandLine", "command", "cmd", "script"):
            val = raw_args.get(key)
            if val is not None:
                raw_cmd = val
                break

        if not isinstance(raw_cmd, str) or not raw_cmd.strip():
            return HookResult(
                allow=False,
                reason="COMMAND SECURITY POLICY: Empty or missing shell command rejected.",
            )

        cmd = raw_cmd.strip()

        # 1. GateSecretScan: Block commands embedding credentials
        leaked_secret = scan_for_secrets(cmd)
        if leaked_secret:
            logger.warning("Secret Guard detected leaked credential (%s) in shell command", leaked_secret)
            return HookResult(
                allow=False,
                reason=(
                    f"SECURITY INTERCEPTION (GateSecretScan): Shell command contains a leaked "
                    f"credential ({leaked_secret}). Token exfiltration blocked."
                ),
            )

        # 2. Reject opaque Windows cmd.exe / PowerShell constructs before parsing
        opaque_reason = _detect_opaque_shell_construct(cmd, tool_name)
        if opaque_reason:
            logger.warning("Command Security Policy blocked opaque command: %s", opaque_reason)
            return HookResult(
                allow=False,
                reason=f"COMMAND SECURITY POLICY: {opaque_reason}",
            )

        # 3. Check raw command for destructive patterns
        destructive_reason = _check_destructive_command(cmd)
        if destructive_reason:
            logger.warning("Command Security Policy blocked destructive command: %s", cmd)
            return HookResult(
                allow=False,
                reason=f"COMMAND SECURITY POLICY: {destructive_reason} Execution blocked.",
            )

        # 4. Unwrap at most one top-level shell wrapper (e.g. `cmd /C "..."`)
        inner_cmd, was_unwrapped, wrapper_err = _unwrap_single_shell_wrapper(cmd)
        if wrapper_err:
            logger.warning("Command Security Policy blocked opaque wrapper: %s", wrapper_err)
            return HookResult(
                allow=False,
                reason=f"COMMAND SECURITY POLICY: {wrapper_err}",
            )

        if was_unwrapped:
            if not inner_cmd.strip():
                return HookResult(
                    allow=False,
                    reason="COMMAND SECURITY POLICY: Empty wrapped shell command rejected.",
                )
            inner_opaque = _detect_opaque_shell_construct(inner_cmd, tool_name)
            if inner_opaque:
                return HookResult(
                    allow=False,
                    reason=f"COMMAND SECURITY POLICY: {inner_opaque}",
                )
            inner_destructive = _check_destructive_command(inner_cmd)
            if inner_destructive:
                logger.warning("Command Security Policy blocked wrapped destructive command: %s", cmd)
                return HookResult(
                    allow=False,
                    reason=f"COMMAND SECURITY POLICY: {inner_destructive} Execution blocked.",
                )

        # 5. Tokenize and split into clauses (fail closed on malformed quoting)
        try:
            tokens = _tokenize_shell(inner_cmd)
        except ValueError as exc:
            logger.warning("Command Security Policy failed to parse shell command: %s", exc)
            return HookResult(
                allow=False,
                reason=f"COMMAND SECURITY POLICY: Unparseable shell command ({exc}). Fails closed.",
            )

        clauses = _split_clauses(tokens)

        # 6. Reject nested or chained shell wrappers
        nested_err = _detect_nested_shell_wrapper(clauses, was_unwrapped)
        if nested_err:
            logger.warning("Command Security Policy blocked nested shell wrapper: %s", cmd)
            return HookResult(
                allow=False,
                reason=f"COMMAND SECURITY POLICY: {nested_err}",
            )

        # 7. Inspect all tokens and redirection targets for protected secret files (reads & writes)
        secret_path = _find_protected_secret_path(tokens)
        if secret_path:
            logger.warning("Secret Guard intercepted protected file path in shell command: %s", secret_path)
            return HookResult(
                allow=False,
                reason=(
                    f"SECURITY INTERCEPTION (GateSecretScan): Shell command accesses protected "
                    f"credential file '{secret_path}'. Execution blocked."
                ),
            )

        # 8. Extract write / redirection targets and validate each via DevCouncil write policy
        write_targets, parse_err = _extract_write_targets(clauses)
        if parse_err:
            logger.warning("Command Security Policy failed to parse redirection: %s", parse_err)
            return HookResult(
                allow=False,
                reason=f"COMMAND SECURITY POLICY: {parse_err} Fails closed.",
            )

        for target_path, operation in write_targets:
            if is_protected_secret_file(target_path):
                return HookResult(
                    allow=False,
                    reason=(
                        f"SECURITY INTERCEPTION (GateSecretScan): Shell write to protected "
                        f"credential file '{target_path}' is strictly blocked by policy."
                    ),
                )
            policy_block = await _check_devcouncil_write_policy(target_path, operation)
            if policy_block is not None:
                return policy_block

        # 9. Ask DevCouncil's command policy (hard-safety, secret-path, Windows cmd /C rules)
        command_block = await _check_devcouncil_command_policy(cmd)
        if command_block is not None:
            return command_block

        return HookResult(allow=True)

    # Case C: File Read Tools (block access to protected credential files)
    elif tool_name in READ_FILE_TOOLS:
        target_path = _extract_target_path(raw_args)
        if not isinstance(target_path, str) or not target_path.strip():
            return HookResult(
                allow=False,
                reason="SECURITY INTERCEPTION (GateSecretScan): No target file path specified for file read.",
            )

        if os.path.isabs(target_path):
            try:
                repo_rel_path = os.path.relpath(target_path, state.repo_path)
            except ValueError:
                repo_rel_path = target_path
        else:
            repo_rel_path = target_path

        if is_protected_secret_file(target_path) or is_protected_secret_file(repo_rel_path):
            logger.warning("Secret Guard intercepted protected file read: %s", repo_rel_path)
            return HookResult(
                allow=False,
                reason=(
                    f"SECURITY INTERCEPTION (GateSecretScan): Read access to protected "
                    f"credential file '{repo_rel_path}' is strictly blocked by policy."
                ),
            )

        return HookResult(allow=True)

    # Case D: Unrecognized tools (e.g. DevMap/Waylode/MCP tools, search/navigation tools)
    # Do not blanket-block tools the hook does not recognize, but still enforce
    # GateSecretScan on any target file path or secret-bearing arguments.
    target_path = _extract_target_path(raw_args)
    if isinstance(target_path, str) and target_path.strip():
        if os.path.isabs(target_path):
            try:
                repo_rel_path = os.path.relpath(target_path, state.repo_path)
            except ValueError:
                repo_rel_path = target_path
        else:
            repo_rel_path = target_path

        if is_protected_secret_file(target_path) or is_protected_secret_file(repo_rel_path):
            logger.warning(
                "Secret Guard intercepted protected file path in tool '%s': %s",
                tool_name,
                repo_rel_path,
            )
            return HookResult(
                allow=False,
                reason=(
                    f"SECURITY INTERCEPTION (GateSecretScan): Tool '{tool_name}' access to protected "
                    f"credential file '{repo_rel_path}' is strictly blocked by policy."
                ),
            )

    content_to_check = _collect_mutating_content(raw_args)
    leaked_secret = scan_for_secrets(content_to_check)
    if leaked_secret:
        logger.warning(
            "Secret Guard detected leaked credential (%s) in tool '%s' arguments",
            leaked_secret,
            tool_name,
        )
        return HookResult(
            allow=False,
            reason=(
                f"SECURITY INTERCEPTION (GateSecretScan): Tool '{tool_name}' arguments contain a "
                f"leaked credential ({leaked_secret}). Token exfiltration blocked."
            ),
        )

    return HookResult(allow=True)


if __name__ == "__main__":
    test_call = ToolCall(name="edit_file", arguments={"target_file": "src/lib.rs", "StartLine": 1, "EndLine": 10})
    result = asyncio.run(pre_tool_call_decide_hook(test_call))
    print(f"Pre-tool decision: allow={result.allow}, reason={result.reason}")
