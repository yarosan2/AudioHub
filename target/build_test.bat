@echo off
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat" >nul
cargo test --manifest-path C:\Dev\AudioHub-port\Cargo.toml 2>&1
