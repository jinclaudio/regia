## ADDED Requirements

### Requirement: Local workspaces
A workspace has an ID, name, absolute local directory and creation time. Threads belong to a workspace and new threads run in its directory. Existing threads are migrated by cwd without data loss. Workspace removal must preserve threads and their data.

#### Scenario: Existing threads migrate
- **WHEN** a database with legacy threads is upgraded
- **THEN** threads sharing a cwd belong to a workspace for that path.

#### Scenario: Creating a thread
- **WHEN** a user creates a thread in a workspace
- **THEN** its cwd is the workspace directory.

### Requirement: Agent configuration
Clients can obtain provider models, supported effort levels and defaults, and choose a provider, model and effort for a thread. Changes to model and effort apply to the next turn. Clients hide unsupported controls when connected to older daemons.

#### Scenario: Change next turn
- **WHEN** the user changes model or effort before submitting a turn
- **THEN** the provider receives the chosen parameters for that turn.

### Requirement: Desktop organization
The sidebar groups threads under collapsible workspaces and allows adding a workspace and creating a thread within one. The status bar identifies the active workspace and agent configuration, while render latency is not displayed by default. Message copy controls align with the message.
