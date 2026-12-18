# nekoterm-report

UI-agnostic problem report assembly and redaction for NekoTerm. Builds the redacted report text from build/OS facts, non-sensitive settings, diagnostic log lines, and in-memory seen connection names (`redact`, `seen`) and, when the last run left one, its crash report (written by the app, redacted again here), without any GUI or network dependency.
