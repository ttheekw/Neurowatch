import sys

from neurowatch.service.paths import restore_host_environment

# Programs this packaged app starts (systemctl, loginctl, the URL opener) get
# the system's own libraries, not the bundle's (see host_environment).
restore_host_environment()

if __name__ == "__main__" and sys.argv[1:2] == ["mcp"]:
    # The local assistant server: an AI app starts it and reads its standard
    # output, so it runs without loading Qt or the desktop app at all.
    from neurowatch.headless import main as headless_main

    sys.exit(headless_main(sys.argv[1:]))

from neurowatch.main import main  # noqa: E402

if __name__ == "__main__":
    main()
