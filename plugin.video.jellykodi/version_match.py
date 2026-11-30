"""Version matching for Up Next. No Kodi imports so it can be unit tested."""


def source_class(name: str) -> str:
    lowered = (name or "").lower()
    if "remux" in lowered:
        return "remux"
    if "bluray" in lowered or "blu-ray" in lowered:
        return "bluray"
    if "web" in lowered:
        return "web"
    return ""


def _same_name(source, name: str) -> bool:
    return (source.get("name") or "").strip().lower() == name


def _pref_match(source, tier: int, hdr: str):
    try:
        source_tier = int(source.get("tier") or 0)
    except (TypeError, ValueError):
        source_tier = 0
    return source_tier == tier and (source.get("hdr") or "").strip().lower() == hdr


def match_sticky(avail, prefer_name, prefer_tier, prefer_hdr):
    """Best-first list. Exact cleaned name, then tier+hdr+class, then tier+hdr, then tier."""
    name = (prefer_name or "").strip().lower()
    if name and name != "default":
        exact = [source for source in avail if _same_name(source, name)]
        if len(exact) == 1:
            return exact[0]
        if len(exact) > 1:
            try:
                tier = int(prefer_tier or 0)
            except (TypeError, ValueError):
                tier = 0
            hdr = (prefer_hdr or "").strip().lower()
            if tier:
                for source in exact:
                    if _pref_match(source, tier, hdr):
                        return source
            return exact[0]
    try:
        tier = int(prefer_tier or 0)
    except (TypeError, ValueError):
        tier = 0
    hdr = (prefer_hdr or "").strip().lower()
    if not tier:
        return None
    same_tier_hdr = []
    same_tier = []
    for source in avail:
        try:
            source_tier = int(source.get("tier") or 0)
        except (TypeError, ValueError):
            source_tier = 0
        if source_tier != tier:
            continue
        same_tier.append(source)
        if (source.get("hdr") or "").strip().lower() == hdr:
            same_tier_hdr.append(source)
    wanted = source_class(prefer_name)
    if wanted:
        for source in same_tier_hdr:
            if source_class(source.get("name") or "") == wanted:
                return source
    if same_tier_hdr:
        return same_tier_hdr[0]
    if same_tier:
        return same_tier[0]
    return None
