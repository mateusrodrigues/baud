# Windows

Baud's Windows app: a WinUI 3 shell in C# over the shared client core, which
it calls through UniFFI (`crates/ffi`). So far it is a trial of that path,
one window that lists the sessions of every server this computer has paired
with, live, each with the names of its tabs. It shows no terminals yet
(#81).

There is no Baud server on Windows. To have one to list, pair with a server
on another machine, whose `baud pair` shows a link, by pasting it into the
client core's example program:

```sh
cargo run -p baud-client-core --example remote -- pair
```

## Building and running

It needs Windows 11 on x64, Rust with the MSVC toolchain and the .NET 10 SDK
or later with the .NET 10 runtime. The Windows App SDK comes from NuGet and
ends up in the build folder, so there is nothing else to install.

Once, from the repo's root, build the generator of the C# bindings, which
goes into the repo's `target` folder (a few minutes):

```sh
dotnet msbuild apps/windows -t:InstallBindgen
```

Then:

```sh
dotnet run --project apps/windows
```

The build runs `cargo build -p baud-ffi`, writes the bindings from the
library it made (`obj/…/core/baud.cs`) and puts the library next to the app.

## Versions that go together

[uniffi-bindgen-cs](https://github.com/NordSecurity/uniffi-bindgen-cs) is not
part of UniFFI, and each of its releases works with one UniFFI version, which
its tag names. To move to another, change `BindgenVersion` in `Baud.csproj`
and the `uniffi` version in `crates/ffi/Cargo.toml` together. The Apple and
Android apps will use the same `crates/ffi`, so they are held to a version
that the C# generator supports.

## What is where

- `MainWindow`: the window.
- `ServerView.cs`: a server as the window shows it. It owns the connection
  (`ServerClient`) and hears from it on the core's own thread, and passes
  what it hears to the window's.
