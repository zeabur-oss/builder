---
default: patch
---

# An older build finishing late no longer replaces the latest image when creation times tie

The controller records the order of new runs for each Build. For existing runs with equal creation times it uses the Build generation and then the run name. Finishing later no longer changes which successful run supplies the image or the Keel notification.
