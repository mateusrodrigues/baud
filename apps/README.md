# apps

Native UI shells, one per platform, over the shared Rust client core
(`crates/client-core`). A shell owns windows, menus, settings, notifications
and input methods; the core owns everything inside a pane. Linux ships first.
