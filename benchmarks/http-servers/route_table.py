"""Generate a Compose override for the Gatel static-4k fallback benchmark."""

import argparse
import json
from pathlib import Path


def configuration(count: int, *, mixed: bool = False, native: bool = False) -> str:
    """Place the measured file behind unrelated exact paths and prefixes."""
    host = "gatel-static" if mixed else "*"
    routes = ['global { http ":8080"; }', f'site "{host}" {{']
    for n in range(1, count):
        path = f"/unused/{n:05d}"
        if native:
            path += "/{id}" if n % 2 else "/{*+path}"
        elif n % 2:
            path += "/*"
        condition = 'match header="x-canary=1"; ' if mixed and n == 2 else ""
        routes.append(f'    route "{path}" {{ {condition}respond status=404 "unused"; }}')
    fallback = "/{**rest}" if native else "/*"
    routes.extend([f'    route "{fallback}" {{ file-server root="/srv/www"; }}', '}', ''])
    return "\n".join(routes)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--native", action="store_true",
                        help="use Salvo parameter, descendant and catch-all templates")
    parser.add_argument("--mixed", action="store_true",
                        help="use the exact benchmark host and one conditional route")
    parser.add_argument("--routes", type=int, default=10_000)
    parser.add_argument("--image", default="gatel-http-bench-gatel:local")
    parser.add_argument("--output-dir", required=True, type=Path)
    args = parser.parse_args()
    if not 1 <= args.routes <= 10_000:
        parser.error("choose between 1 and 10,000 routes")
    if args.mixed and args.routes < 3:
        parser.error("--mixed requires at least three routes")
    folder = args.output_dir.resolve()
    folder.mkdir(parents=True, exist_ok=True)
    config = folder / "routes.kdl"
    config.write_text(configuration(args.routes, mixed=args.mixed, native=args.native), encoding="utf-8")
    services = {
        "gatel-static": {
            "image": args.image,
            "volumes": [{
                "type": "bind", "source": config.as_posix(),
                "target": "/etc/gatel/gatel.kdl", "read_only": True,
            }],
        },
        "gatel-proxy": {"image": args.image},
    }
    override = folder / "routes.yml"
    override.write_text(json.dumps({"services": services}, indent=2), encoding="utf-8")
    print(override)


if __name__ == "__main__":
    main()
