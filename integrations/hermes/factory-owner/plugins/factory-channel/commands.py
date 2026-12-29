"""The phrases that code answers by itself, typed or spoken, in English and Portuguese. The model never sees them."""
from __future__ import annotations

import re

_POLITE = r"(?:(?:hey|hi|oi|olá|yes|yeah|ok|okay|sim|please|por favor|can you|pode|me|show|give|send|mostra|mostre|manda|the|an?|o|as?|os|um|uma|my|meus|minhas|all|open)[\s,.!]+)*"
_TAIL = r"(?:[\s,]+(?:please|por favor|now|agora|right now|today|hoje))*[\s.!?]*"
PHRASES = {
    "overview": r"overview|status|summary|dashboard|what'?s (?:up|going on|happening)(?: with (?:the|this) project)?|how(?:'s| is) it going|how are we doing|resumo|vis[ãa]o geral|painel|como (?:est[áa]|vai)(?: (?:o projeto|indo|tudo))?|o que (?:est[áa]|t[áa]) acontecendo",
    "needs": r"needs?(?: me| you)?|items?|pending|what(?:'?s| is) (?:pending|waiting|left)(?: (?:on|for|from) me)?|what (?:do you need|needs)(?: from)?(?: me)?|pend[êe]ncias|pendente|o que (?:voc[êe] )?precisa(?: de mim)?|o que (?:est[áa]|t[áa]) pendente|o que falta",
    "next": r"next(?: one| item)?|guide me(?: through (?:each|them|it))?|one (?:by one|at a time)|pr[óo]xim[ao]|um por um|me guia",
    "prs": r"prs?|pull requests?",
    "issues": r"issues?",
    "actions": r"actions?|runs?|ci|checks",
    "proof": r"proof|mvp|goal|progress|prova|meta|progresso",
    "pause": r"pause(?: (?:it|the work|work|everything))?|pausa(?:r)?(?: (?:o trabalho|tudo))?",
    "resume": r"resume(?: (?:it|the work|work|everything))?|unpause|continuar?(?: o trabalho)?|retomar?(?: o trabalho)?",
    "help": r"help|start|ajuda|commands|comandos",
    "confirm": r"confirm(?:ed|o|a|ar|ado)?(?:[\s,]+(?:it|that|this|isso))?",
    "cancel": r"cancel(?:led|ed|a|ar|o|ado)?(?:[\s,]+(?:it|that|this|isso))?",
}
_RX = {k: re.compile(_POLITE + "(?:" + v + ")" + _TAIL, re.I) for k, v in PHRASES.items()}
_ITEM = re.compile(_POLITE + r"(?:item|number|n[úu]mero|#)\s*(\d+)" + _TAIL, re.I)
MENU = [("overview", "What is happening, with links"), ("needs", "What waits for you"), ("next", "One decision at a time"), ("prs", "Pull requests"),
        ("proof", "How far the goal is"), ("actions", "Latest GitHub runs"), ("issues", "Open issues"), ("pause", "Pause the work"), ("resume", "Resume the work"), ("help", "What I can do")]


def words(message) -> str:
    """The owner's own words, without the quoted card or the voice-note wrapper that Hermes adds."""
    if not isinstance(message, str):
        return ""
    text = message.strip()
    if text.startswith("[Repl") and "]\n\n" in text:
        text = text.rsplit("]\n\n", 1)[1]
    clip = re.fullmatch(r'"([^"]*)"\n\[User sent audio: [^\]\n]*\]', text)
    return (clip.group(1) if clip else text).strip()


def match(message) -> tuple[str, int | None] | None:
    text = re.sub(r"^/(\w+)(?:@\w+)?", r"\1", words(message)).replace("’", "'")
    m = _ITEM.fullmatch(text)
    if m:
        return "item", int(m.group(1))
    if text.endswith("?") and re.match(r"(?i)\W*(?:confirm|cancel|pause|resume|pausa|continua|retoma)", text):
        return None
    return next(((name, None) for name, rx in _RX.items() if rx.fullmatch(text)), None)
