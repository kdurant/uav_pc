# 本地运行web服务器，局域网可以访问
document_local:
    # mdbook serve ~/work/uav_pc/doc/ --open
    mdbook serve ./doc --hostname 0.0.0.0  --open

document_remote:
    scp -r doc/* wj@47.96.101.118:/home/wj/document/uav_doc

host-run:
    cd app && npm run tauri dev

build-cli:
    cargo build --release -p uav-cli
