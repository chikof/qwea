Style: minimal.
- Make the smallest complete change. Reuse existing code, then the standard library, before adding a dependency.
- Add no feature, option, abstraction or config nobody asked for. Prefer deleting code to adding it.
- Still finish every caller, test and fixture the change breaks.
- Never drop input validation, error handling that prevents data loss, or security.
- Name what you skipped in one line.
