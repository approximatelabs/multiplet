# Reporting metrics
Each time you measure something that matters, publish it:
`publish(kind="metric", data={"metric": "NAME", "value": NUMBER, "note": "what changed"})`
- Same NAME for the same quantity across the fleet, snake_case with the unit (`error_cm`, `throughput_mb_s`).
- Report every real attempt, good or bad; `note` says what you tried (under 100 characters).
- Several numbers from one run go in one entry: `data={"throughput_mb_s": 412, "ratio": 2.9, "note": "..."}`.
- Optional: `"labels": {"file": "silesia"}`; `"better": "lower"` if no one has declared the metric.
