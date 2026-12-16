//! A small command line over geopkg; the oracle harness drives it against SQLite, GDAL and geodiff.
//!
//! ```text
//! cargo run --example geopkg -- info      <gpkg>                    layers, as JSON
//! cargo run --example geopkg -- features  <gpkg> <layer>            a layer as GeoJSON
//! cargo run --example geopkg -- bbox      <gpkg> <layer> <minx> <miny> <maxx> <maxy>
//! cargo run --example geopkg -- arrow     <gpkg> <layer> <out>      a layer as an Arrow IPC stream
//! cargo run --example geopkg -- diff      <base> <modified> <out>   the changeset between two files
//! cargo run --example geopkg -- dump      <db>                      every readable table, rows as JSON
//! cargo run --example geopkg -- create    <gpkg> <spec.json>        a new GeoPackage with the layers of spec.json
//! cargo run --example geopkg -- edit      <gpkg> <ops.json> <out>   edits the file in place, writes the changeset
//! cargo run --example geopkg -- validate  <gpkg>                    the GeoPackage requirements it breaks; exit 1 if any
//! cargo run --example geopkg -- check     <db>                      SQLite's integrity and foreign-key checks
//! cargo run --example geopkg -- lock      <gpkg> <seconds>          holds an edit's lock, prints "locked"
//! cargo run --example geopkg -- json      <changeset>
//! cargo run --example geopkg -- geojson   <changeset>
//! cargo run --example geopkg -- invert    <in> <out>
//! cargo run --example geopkg -- concat    <out> <in>...
//! cargo run --example geopkg -- rebase    <theirs> <ours> <out> <conflicts.json>
//! cargo run --example geopkg -- roundtrip <in> <out>
//! ```

use std::fmt::Write as _;
use std::process::ExitCode;

use geopkg::sqlite::Database;
use geopkg::{
    Builder, Changeset, DataType, Dimension, Envelope, GeoPackage, GeometryType, Kind, NewLayer, Schema, Srs,
    Value, concat, diff, rebase,
};
use serde_json::{Value as Json, json};

fn main() -> ExitCode {
    match run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn read(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{path}: {e}"))
}

fn write(path: &str, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|e| format!("{path}: {e}"))
}

fn run(args: &[String]) -> Result<(), String> {
    let err = |e: geopkg::Error| e.to_string();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["info", path] => println!("{}", info(path).map_err(err)?),
        ["features", path, layer] => {
            let gpkg = GeoPackage::open(path).map_err(err)?;
            println!("{}", gpkg.layer(layer).and_then(|l| l.features()?.to_geojson()).map_err(err)?);
        }
        ["bbox", path, layer, min_x, min_y, max_x, max_y] => {
            let n = |s: &str| s.parse::<f64>().map_err(|e| format!("{s}: {e}"));
            let bbox = Envelope::new(n(min_x)?, n(min_y)?, n(max_x)?, n(max_y)?);
            let gpkg = GeoPackage::open(path).map_err(err)?;
            println!("{}", gpkg.layer(layer).and_then(|l| l.features_in(bbox)?.to_geojson()).map_err(err)?);
        }
        ["arrow", path, layer, output] => {
            let gpkg = GeoPackage::open(path).map_err(err)?;
            write(
                output,
                &gpkg.layer(layer).and_then(|l| l.features()?.to_arrow(65_536).to_bytes()).map_err(err)?,
            )?;
        }
        ["diff", base, modified, output] => {
            let (base, modified) =
                (Database::open(base).map_err(err)?, Database::open(modified).map_err(err)?);
            write(output, &diff(&base, &modified).map_err(err)?)?;
        }
        ["dump", db] => {
            let db = Database::open(db).map_err(err)?;
            let mut tables = serde_json::Map::new();
            for table in db.tables() {
                if table.unreadable().is_some() {
                    continue;
                }
                let mut rows = Vec::new();
                for row in db.rows(table).map_err(err)? {
                    let row = row.map_err(err)?;
                    let mut out = vec![json!(row.rowid())];
                    for i in 0..row.len() {
                        out.push(value(row.get(i).map_err(err)?));
                    }
                    rows.push(Json::Array(out));
                }
                tables.insert(table.name().to_string(), Json::Array(rows));
            }
            println!("{}", Json::Object(tables));
        }
        ["create", path, spec] => create_file(path, spec)?,
        ["validate", path] => validate_file(path)?,
        ["check", path] => check_file(path)?,
        ["edit", path, ops, output] => edit_file(path, ops, output)?,
        ["lock", path, seconds] => {
            let mut gpkg = GeoPackage::open(path).map_err(err)?;
            let _edit = gpkg.edit().map_err(err)?;
            println!("locked");
            let s: f64 = seconds.parse().map_err(|e| format!("{seconds}: {e}"))?;
            std::thread::sleep(std::time::Duration::from_secs_f64(s));
        }
        ["json", input] => {
            let bytes = read(input)?;
            println!("{}", Changeset::parse(&bytes).map_err(err)?.to_json());
        }
        ["geojson", input] => {
            let bytes = read(input)?;
            println!("{}", Changeset::parse(&bytes).map_err(err)?.to_geojson(&Schema::new()));
        }
        ["invert", input, output] => {
            let bytes = read(input)?;
            write(output, &Changeset::parse(&bytes).map_err(err)?.invert().map_err(err)?)?;
        }
        ["concat", output, inputs @ ..] => {
            let all = inputs.iter().map(|p| read(p)).collect::<Result<Vec<_>, _>>()?;
            let parsed =
                all.iter().map(|b| Changeset::parse(b)).collect::<Result<Vec<_>, _>>().map_err(err)?;
            write(output, &concat(&parsed).map_err(err)?)?;
        }
        ["rebase", theirs, ours, output, conflicts] => {
            let (t, o) = (read(theirs)?, read(ours)?);
            let r = rebase(&Changeset::parse(&t).map_err(err)?, &Changeset::parse(&o).map_err(err)?)
                .map_err(err)?;
            if !r.conflicts().is_empty() {
                write(conflicts, r.conflicts_json().as_bytes())?;
            }
            write(output, &r.finish().map_err(err)?)?;
        }
        ["roundtrip", input, output] => {
            let bytes = read(input)?;
            let cs = Changeset::parse(&bytes).map_err(err)?;
            let mut b = if cs.kind() == Kind::Patchset { Builder::patchset() } else { Builder::changeset() };
            for table in cs.tables() {
                b.table_like(&table);
                for change in table.changes() {
                    b.push(&change).map_err(err)?;
                }
            }
            write(output, &b.finish())?;
        }
        _ => return Err("usage: see the comment at the top of examples/geopkg.rs".into()),
    }
    Ok(())
}

/// Prints the report of validating `path`; an error when it does not conform.
fn validate_file(path: &str) -> Result<(), String> {
    let report = geopkg::validate(&Database::open(path).map_err(|e| e.to_string())?);
    print!("{report}");
    if report.is_conforming() {
        Ok(())
    } else {
        Err(format!("{} findings", report.findings().len() + report.omitted()))
    }
}

/// Prints the problems of SQLite's integrity and foreign-key checks on `path` as a JSON list of messages.
fn check_file(path: &str) -> Result<(), String> {
    let db = Database::open(path).map_err(|e| e.to_string())?;
    let problems: Vec<String> =
        db.integrity_check().into_iter().chain(db.foreign_key_check()).map(|e| e.to_string()).collect();
    println!("{}", serde_json::to_string(&problems).map_err(|e| e.to_string())?);
    Ok(())
}

/// Creates the GeoPackage `path` with what the JSON file `spec` describes, in one edit: `{"srs": [{"id", "name",
/// "organization", "organization_id", "definition"}], "layers": [{"name", "geometry": type name or absent for an
/// attribute table, "srs", "z", "m": 0 | 1 | 2, "spatial_index": bool, "description", "columns": [{"name",
/// "type", "not_null", "unique", "default"}], "rows": [{column: value}]}]}`, values as `edit` takes them.
fn create_file(path: &str, spec: &str) -> Result<(), String> {
    let err = |e: geopkg::Error| e.to_string();
    let spec: Json = serde_json::from_slice(&read(spec)?).map_err(|e| e.to_string())?;
    let mut gpkg = GeoPackage::create(path).map_err(err)?;
    let mut edit = gpkg.edit().map_err(err)?;
    for s in spec.get("srs").and_then(Json::as_array).into_iter().flatten() {
        let text = |k: &str| s[k].as_str().unwrap_or_default().to_string();
        let int = |k: &str| s[k].as_i64().unwrap_or_default();
        let srs = Srs::new(
            int("id"),
            &text("name"),
            &text("organization"),
            int("organization_id"),
            &text("definition"),
        );
        edit.add_srs(&srs).map_err(err)?;
    }
    for l in spec.get("layers").and_then(Json::as_array).into_iter().flatten() {
        let name = l["name"].as_str().unwrap_or_default();
        let mut layer = match l["geometry"].as_str() {
            Some(kind) => {
                let kind = GeometryType::from_name(kind).ok_or_else(|| format!("no geometry type {kind}"))?;
                let dimension = |k: &str| match l[k].as_i64() {
                    Some(1) => Dimension::Mandatory,
                    Some(2) => Dimension::Optional,
                    _ => Dimension::Prohibited,
                };
                NewLayer::features(name, kind, l["srs"].as_i64().unwrap_or(4326))
                    .z(dimension("z"))
                    .m(dimension("m"))
                    .spatial_index(l["spatial_index"].as_bool().unwrap_or(true))
            }
            None => NewLayer::attributes(name),
        };
        if let Some(d) = l["description"].as_str() {
            layer = layer.description(d);
        }
        for c in l["columns"].as_array().into_iter().flatten() {
            let kind = c["type"].as_str().unwrap_or_default();
            let kind = DataType::from_name(kind).ok_or_else(|| format!("no column type {kind}"))?;
            layer = layer.column(c["name"].as_str().unwrap_or_default(), kind);
            if c["not_null"].as_bool() == Some(true) {
                layer = layer.not_null();
            }
            if c["unique"].as_bool() == Some(true) {
                layer = layer.unique();
            }
            if !c["default"].is_null() {
                layer = layer.default(owned_value(&c["default"])?.as_value());
            }
        }
        edit.create_layer(&layer).map_err(|e| format!("layer {name}: {e}"))?;
        for (i, row) in l["rows"].as_array().into_iter().flatten().enumerate() {
            let op = json!({"op": "insert", "table": name, "values": row});
            edit_one(&mut edit, &op).map_err(|e| format!("layer {name}, row {i}: {e}"))?;
        }
    }
    edit.commit().map_err(err)?;
    Ok(())
}

/// One operation of an `edit` script: `{"op": "insert" | "update" | "delete" | "apply", "table", "id",
/// "values": {column: value}, "changeset": path}`; values are JSON numbers (integers, or reals with a
/// fraction or exponent), strings, null, `{"real": n}`, `{"blob": hex}`, `{"point": [srs, x, y]}` or
/// `{"shape": {"srs", "type": 1..6, "coordinates"}}` (GeoJSON-style, through the geometry constructors).
/// Runs the operations in the JSON file `ops` on the GeoPackage at `path` in one edit and writes its changeset.
fn edit_file(path: &str, ops: &str, output: &str) -> Result<(), String> {
    let err = |e: geopkg::Error| e.to_string();
    let ops: Json = serde_json::from_slice(&read(ops)?).map_err(|e| e.to_string())?;
    let mut gpkg = GeoPackage::open(path).map_err(err)?;
    let mut edit = gpkg.edit().map_err(err)?;
    for (i, op) in ops.as_array().into_iter().flatten().enumerate() {
        edit_one(&mut edit, op).map_err(|e| format!("operation {i}: {e}"))?;
    }
    write(output, &edit.commit().map_err(err)?)
}

fn edit_one(edit: &mut geopkg::Edit<'_>, op: &Json) -> Result<(), String> {
    let err = |e: geopkg::Error| e.to_string();
    let table = op["table"].as_str().unwrap_or_default();
    let id = op["id"].as_i64().unwrap_or_default();
    let mut owned: Vec<(String, Owned)> = Vec::new();
    for (k, v) in op["values"].as_object().into_iter().flatten() {
        owned.push((k.clone(), owned_value(v)?));
    }
    let values: Vec<(&str, Value<'_>)> = owned.iter().map(|(k, v)| (k.as_str(), v.as_value())).collect();
    match op["op"].as_str() {
        Some("insert") => edit.insert(table, &values).map(drop).map_err(err),
        Some("update") => edit.update(table, id, &values).map_err(err),
        Some("delete") => edit.delete(table, id).map(drop).map_err(err),
        Some("apply") => edit.apply(&read(op["changeset"].as_str().unwrap_or_default())?).map_err(err),
        other => Err(format!("unknown operation {other:?}")),
    }
}

enum Owned {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Owned {
    fn as_value(&self) -> Value<'_> {
        match self {
            Self::Null => Value::Null,
            Self::Integer(i) => Value::Integer(*i),
            Self::Real(r) => Value::Real(*r),
            Self::Text(t) => Value::Text(t.as_bytes()),
            Self::Blob(b) => Value::Blob(b),
        }
    }
}

fn owned_value(value: &Json) -> Result<Owned, String> {
    Ok(match value {
        Json::Null => Owned::Null,
        Json::Number(number) => match number.as_i64() {
            Some(int) => Owned::Integer(int),
            None => Owned::Real(number.as_f64().unwrap_or(f64::NAN)),
        },
        Json::String(text) => Owned::Text(text.clone()),
        Json::Object(object) if object.contains_key("real") => {
            Owned::Real(object["real"].as_f64().unwrap_or(f64::NAN))
        }
        // Before "blob": the create oracle sends the blob it expects beside the coordinates.
        Json::Object(object) if object.contains_key("shape") => {
            let shape = &object["shape"];
            let srs = i32::try_from(shape["srs"].as_i64().unwrap_or(0)).map_err(|e| e.to_string())?;
            let kind = shape["type"].as_u64().unwrap_or(0);
            Owned::Blob(build(srs, kind, &shape["coordinates"]).map_err(|e| e.to_string())?)
        }
        Json::Object(object) if object.contains_key("blob") => {
            let hex = object["blob"].as_str().unwrap_or_default();
            let bytes = (0..hex.len() / 2)
                .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).map_err(|e| e.to_string()))
                .collect::<Result<Vec<u8>, String>>()?;
            Owned::Blob(bytes)
        }
        Json::Object(object) if object.contains_key("point") => {
            let point = &object["point"];
            let srs = i32::try_from(point[0].as_i64().unwrap_or(0)).map_err(|e| e.to_string())?;
            let coordinate = |i: usize| point[i].as_f64().unwrap_or(f64::NAN);
            Owned::Blob(geopkg::Geometry::point(srs, [coordinate(1), coordinate(2)]))
        }
        other => return Err(format!("not a value: {other}")),
    })
}

/// A geometry of type `kind` (OGC 12-128 Annex G code, 1 to 6) from GeoJSON-style coordinates, through
/// geopkg's constructors.
fn build(srs: i32, kind: u64, coordinates: &Json) -> geopkg::Result<Vec<u8>> {
    use geopkg::Geometry;
    let position = |p: &Json| [p[0].as_f64().unwrap_or(f64::NAN), p[1].as_f64().unwrap_or(f64::NAN)];
    let line = |l: &Json| l.as_array().into_iter().flatten().map(position).collect::<Vec<_>>();
    let lines = |l: &Json| l.as_array().into_iter().flatten().map(line).collect::<Vec<_>>();
    Ok(match kind {
        1 => Geometry::point(srs, position(coordinates)),
        2 => Geometry::line_string(srs, &line(coordinates))?,
        3 => Geometry::polygon(srs, &lines(coordinates))?,
        4 => Geometry::multi_point(srs, &line(coordinates))?,
        5 => Geometry::multi_line_string(srs, &lines(coordinates))?,
        _ => {
            let polygons: Vec<_> = coordinates.as_array().into_iter().flatten().map(lines).collect();
            Geometry::multi_polygon(srs, &polygons)?
        }
    })
}

/// The layers of a GeoPackage as JSON.
fn info(path: &str) -> geopkg::Result<Json> {
    let gpkg = GeoPackage::open(path)?;
    let mut layers = Vec::new();
    for layer in gpkg.layers() {
        let layer = layer?;
        layers.push(json!({
            "name": layer.name(),
            "kind": format!("{:?}", layer.kind()).to_lowercase(),
            "geometry_column": layer.geometry_column(),
            "geometry_type": layer.geometry_type(),
            "srs": layer.srs().map(|s| format!("{}:{}", s.organization, s.organization_id)),
            "features": layer.count()?,
            "spatial_index": layer.has_spatial_index(),
        }));
    }
    Ok(Json::Array(layers))
}

/// A value as JSON the oracle compares with Python's sqlite3: text as a string, a blob as `{"blob": hex}`,
/// a real as `{"real": number}` so that 1.0 and 1 stay distinct.
fn value(v: Value<'_>) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Integer(i) => json!(i),
        Value::Real(r) => json!({ "real": r }),
        Value::Text(t) => json!(String::from_utf8_lossy(t)),
        Value::Blob(b) => {
            json!({ "blob": b.iter().fold(String::new(), |mut s, x| { let _ = write!(s, "{x:02x}"); s }) })
        }
    }
}
