# /// script
# requires-python = ">=3.11"
# dependencies = ["jsonschema[format]==4.26.0", "openapi-spec-validator==0.7.2"]
# ///

"""Check the published contracts and offline example payloads."""

import json
import tomllib
from pathlib import Path

from jsonschema import Draft202012Validator
from openapi_spec_validator import validate
from referencing import Registry, Resource

root = Path(__file__).resolve().parents[1] / "specification"
schema_dir = root / "schemas"
schemas = {
    path.name: json.loads(path.read_text(encoding="utf-8"))
    for path in sorted(schema_dir.glob("*.schema.json"))
}

registry = Registry().with_resources(
    ((schema_dir / name).as_uri(), Resource.from_contents(schema))
    for name, schema in schemas.items()
)

for schema in schemas.values():
    Draft202012Validator.check_schema(schema)

for example, schema_name in (
    ("tenon.toml", "config.schema.json"),
    ("workflow.json", "workflow.schema.json"),
    ("schedule.json", "schedule.schema.json"),
    ("execution-contract.json", "execution-contract.schema.json"),
):
    source = (root / "examples" / example).read_text(encoding="utf-8")
    value = tomllib.loads(source) if example.endswith(".toml") else json.loads(source)
    Draft202012Validator(
        schemas[schema_name],
        registry=registry,
        format_checker=Draft202012Validator.FORMAT_CHECKER,
    ).validate(value)

openapi = schema_dir / "openapi.json"
validate(json.loads(openapi.read_text(encoding="utf-8")), base_uri=openapi.as_uri())
print("Validated JSON Schemas, OpenAPI and four examples")
