# Workspace and agent selection

## Why
Threads currently inherit the desktop process directory and users cannot choose the model or reasoning effort for their work.

## What changes
Introduce local workspaces and migrate existing threads by cwd. Expose workspace management through the daemon, CLI, and desktop. Negotiate provider model and effort capabilities and apply selections to subsequent turns. Remove render latency from the default status bar and align message copy controls with content.
