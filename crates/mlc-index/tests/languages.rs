//! Symbol extraction per language.

use mlc_index::{Lang, Symbol, SymbolKind, extract_symbols};

fn find<'a>(syms: &'a [Symbol], name: &str) -> &'a Symbol {
    syms.iter().find(|s| s.name == name).unwrap_or_else(|| {
        panic!("symbol {name} not found in {:#?}", syms.iter().map(|s| (&s.name, s.kind)).collect::<Vec<_>>())
    })
}

fn dump(syms: &[Symbol]) {
    for s in syms {
        eprintln!(
            "{:>4} {:<10?} d{} {:<20} scope={:?} qual={:?} local={} | {}",
            s.line, s.kind, s.depth, s.name, s.scope, s.qual, s.local, s.signature
        );
    }
}

#[test]
fn rust_symbols() {
    let src = r#"
//! docs
use std::fmt;

pub const MAX: usize = 10;
static GLOBAL: u8 = 1;

/// A thing.
#[derive(Debug)]
pub struct Point<T> {
    pub x: T,
    y: T,
}

pub enum Shape {
    Circle(f32),
    Square { side: f32 },
}

pub trait Area {
    type Output;
    fn area(&self) -> f32;
    fn describe(&self) -> String { String::new() }
}

impl<T: Copy> Point<T> {
    pub fn new(x: T, y: T) -> Self {
        fn helper() {}
        Point { x, y }
    }
}

impl fmt::Display for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ok(())
    }
}

pub mod inner {
    pub fn nested_fn(
        a: u32,
        b: u32,
    ) -> u32 where u32: Copy {
        a + b
    }
}

macro_rules! my_macro { () => {} }

pub type Alias = Point<u8>;
"#;
    let syms = extract_symbols(Lang::Rust, src.as_bytes());
    dump(&syms);
    assert_eq!(find(&syms, "MAX").kind, SymbolKind::Constant);
    assert_eq!(find(&syms, "GLOBAL").kind, SymbolKind::Constant);
    let p = find(&syms, "Point");
    assert_eq!(p.kind, SymbolKind::Struct);
    assert_eq!(p.line, 10);
    assert_eq!(p.signature, "pub struct Point<T>");
    assert_eq!(p.depth, 0);
    let x = find(&syms, "x");
    assert_eq!(x.kind, SymbolKind::Field);
    assert_eq!(x.scope.as_deref(), Some("struct Point"));
    assert_eq!(find(&syms, "Shape").kind, SymbolKind::Enum);
    assert_eq!(find(&syms, "Circle").kind, SymbolKind::Constant);
    assert_eq!(find(&syms, "Area").kind, SymbolKind::Trait);
    let area = find(&syms, "area");
    assert_eq!(area.kind, SymbolKind::Method);
    assert_eq!(area.scope.as_deref(), Some("trait Area"));
    assert_eq!(find(&syms, "Output").kind, SymbolKind::Type);
    let new = find(&syms, "new");
    assert_eq!(new.kind, SymbolKind::Method);
    assert_eq!(new.scope.as_deref(), Some("impl Point<T>"));
    assert_eq!(new.qual.as_deref(), Some("Point"));
    assert!(new.header);
    assert_eq!(new.signature, "pub fn new(x: T, y: T) -> Self");
    let helper = find(&syms, "helper");
    assert!(helper.local);
    assert_eq!(helper.kind, SymbolKind::Function);
    let fmt = find(&syms, "fmt");
    assert_eq!(fmt.scope.as_deref(), Some("impl fmt::Display for Shape"));
    assert_eq!(find(&syms, "inner").kind, SymbolKind::Module);
    let nested = find(&syms, "nested_fn");
    assert_eq!(nested.kind, SymbolKind::Function);
    assert_eq!(nested.scope.as_deref(), Some("mod inner"));
    assert_eq!(nested.signature, "pub fn nested_fn( a: u32, b: u32, ) -> u32 where u32: Copy");
    assert_eq!(find(&syms, "my_macro").kind, SymbolKind::Macro);
    assert_eq!(find(&syms, "Alias").kind, SymbolKind::Type);
}

#[test]
fn typescript_symbols() {
    let src = r#"
import { x } from "./x";

export interface User {
  id: string;
  greet(name: string): void;
}

export type Id = string | number;

export enum Color { Red, Green = 2 }

export class Service extends Base {
  private count = 0;
  constructor(private readonly db: Db) { super(); }
  async fetchUser(id: Id): Promise<User> {
    const local = 1;
    return this.db.get(id);
  }
}

export function helper(a: number): number {
  return a;
}

export const handler = async (req: Request) => {
  return new Response();
};

const LIMIT = 5;
let counter = 0;

namespace Util {
  export function inside() {}
}
"#;
    for lang in [Lang::TypeScript, Lang::Tsx] {
        let syms = extract_symbols(lang, src.as_bytes());
        dump(&syms);
        assert_eq!(find(&syms, "User").kind, SymbolKind::Interface);
        assert_eq!(find(&syms, "greet").kind, SymbolKind::Method);
        assert_eq!(find(&syms, "id").kind, SymbolKind::Field);
        assert_eq!(find(&syms, "Id").kind, SymbolKind::Type);
        assert_eq!(find(&syms, "Color").kind, SymbolKind::Enum);
        assert_eq!(find(&syms, "Red").kind, SymbolKind::Constant);
        assert_eq!(find(&syms, "Green").kind, SymbolKind::Constant);
        let svc = find(&syms, "Service");
        assert_eq!(svc.kind, SymbolKind::Class);
        assert_eq!(svc.signature, "export class Service extends Base");
        let fu = find(&syms, "fetchUser");
        assert_eq!(fu.kind, SymbolKind::Method);
        assert_eq!(fu.scope.as_deref(), Some("class Service"));
        assert_eq!(fu.signature, "async fetchUser(id: Id): Promise<User>");
        assert!(!syms.iter().any(|s| s.name == "local"), "locals are dropped");
        assert_eq!(find(&syms, "count").kind, SymbolKind::Field);
        let h = find(&syms, "helper");
        assert_eq!(h.kind, SymbolKind::Function);
        assert_eq!(h.signature, "export function helper(a: number): number");
        let handler = find(&syms, "handler");
        assert_eq!(handler.kind, SymbolKind::Function);
        assert!(handler.signature.starts_with("export const handler = async"), "{}", handler.signature);
        assert_eq!(find(&syms, "LIMIT").kind, SymbolKind::Constant);
        assert_eq!(find(&syms, "counter").kind, SymbolKind::Variable);
        assert_eq!(find(&syms, "Util").kind, SymbolKind::Module);
        assert_eq!(find(&syms, "inside").scope.as_deref(), Some("namespace Util"));
    }
}

#[test]
fn tsx_component() {
    let src = r#"
export function App({ title }: Props) {
  return <div className="app">{title}</div>;
}
export const Button = (p: { label: string }) => <button>{p.label}</button>;
"#;
    let syms = extract_symbols(Lang::Tsx, src.as_bytes());
    dump(&syms);
    assert_eq!(find(&syms, "App").kind, SymbolKind::Function);
    assert_eq!(find(&syms, "Button").kind, SymbolKind::Function);
}

#[test]
fn javascript_symbols() {
    let src = r#"
export class Widget {
  size = 3;
  render() { return 1; }
  static create() {}
}
function topLevel(a, b) { const inner = () => 1; return inner(); }
const arrow = (x) => x * 2;
var legacy = function () {};
module.exports = { topLevel };
"#;
    let syms = extract_symbols(Lang::JavaScript, src.as_bytes());
    dump(&syms);
    assert_eq!(find(&syms, "Widget").kind, SymbolKind::Class);
    assert_eq!(find(&syms, "render").kind, SymbolKind::Method);
    assert_eq!(find(&syms, "create").scope.as_deref(), Some("class Widget"));
    assert_eq!(find(&syms, "size").kind, SymbolKind::Field);
    assert_eq!(find(&syms, "topLevel").kind, SymbolKind::Function);
    assert_eq!(find(&syms, "topLevel").signature, "function topLevel(a, b)");
    assert_eq!(find(&syms, "arrow").kind, SymbolKind::Function);
    assert_eq!(find(&syms, "legacy").kind, SymbolKind::Function);
    let inner = find(&syms, "inner");
    assert!(inner.local);
}

#[test]
fn python_symbols() {
    let src = r#"
import os

MAX_SIZE = 100
default_name = "x"

class Animal(Base):
    """Doc."""
    legs = 4

    def __init__(self, name):
        self.name = name

    @property
    def speak(self) -> str:
        def inner():
            pass
        return "..."

def main(argv: list[str]) -> int:
    return 0

async def fetch(url):
    pass
"#;
    let syms = extract_symbols(Lang::Python, src.as_bytes());
    dump(&syms);
    assert_eq!(find(&syms, "MAX_SIZE").kind, SymbolKind::Constant);
    assert_eq!(find(&syms, "default_name").kind, SymbolKind::Variable);
    let a = find(&syms, "Animal");
    assert_eq!(a.kind, SymbolKind::Class);
    assert_eq!(a.signature, "class Animal(Base)");
    assert_eq!(a.line, 7);
    assert_eq!(find(&syms, "legs").kind, SymbolKind::Field);
    let init = find(&syms, "__init__");
    assert_eq!(init.kind, SymbolKind::Method);
    assert_eq!(init.scope.as_deref(), Some("class Animal"));
    let speak = find(&syms, "speak");
    assert_eq!(speak.kind, SymbolKind::Method);
    assert_eq!(speak.signature, "def speak(self) -> str");
    assert!(find(&syms, "inner").local);
    assert_eq!(find(&syms, "main").kind, SymbolKind::Function);
    assert_eq!(find(&syms, "main").signature, "def main(argv: list[str]) -> int");
    assert_eq!(find(&syms, "fetch").signature, "async def fetch(url)");
}

#[test]
fn go_symbols() {
    let src = r#"
package server

const Version = "1.0"

const (
	ModeA = iota
	ModeB
)

var DefaultPort = 8080

type Server struct {
	Addr string
	port int
}

type Handler interface {
	Serve(req *Request) error
}

type ID = string

func New(addr string) *Server {
	var x int
	return &Server{Addr: addr}
}

func (s *Server) Start() error {
	return nil
}

func (s Server) Stop[T any]() {}
"#;
    let syms = extract_symbols(Lang::Go, src.as_bytes());
    dump(&syms);
    assert_eq!(find(&syms, "Version").kind, SymbolKind::Constant);
    assert_eq!(find(&syms, "ModeB").kind, SymbolKind::Constant);
    assert_eq!(find(&syms, "ModeA").signature, "const ModeA = iota");
    assert_eq!(find(&syms, "DefaultPort").kind, SymbolKind::Variable);
    let s = find(&syms, "Server");
    assert_eq!(s.kind, SymbolKind::Struct);
    assert_eq!(s.signature, "type Server struct");
    assert_eq!(find(&syms, "Addr").scope.as_deref(), Some("type Server"));
    assert_eq!(find(&syms, "Handler").kind, SymbolKind::Interface);
    assert_eq!(find(&syms, "Serve").kind, SymbolKind::Method);
    assert_eq!(find(&syms, "ID").kind, SymbolKind::Type);
    assert_eq!(find(&syms, "New").kind, SymbolKind::Function);
    assert!(!syms.iter().any(|s| s.name == "x"));
    let start = find(&syms, "Start");
    assert_eq!(start.kind, SymbolKind::Method);
    assert_eq!(start.scope.as_deref(), Some("type Server"));
    assert_eq!(start.signature, "func (s *Server) Start() error");
}

#[test]
fn c_symbols() {
    let src = r#"
#include <stdio.h>
#define MAX 10
#define SQUARE(x) ((x) * (x))

struct point {
    int x;
    int *y;
};

typedef struct {
    char name[32];
} person_t;

enum color { RED, GREEN };

static int counter = 0;

int add(int a, int b);

static char *dup_str(const char *s) {
    return NULL;
}

int main(int argc, char **argv) {
    int local = 0;
    return add(1, 2);
}
"#;
    let syms = extract_symbols(Lang::C, src.as_bytes());
    dump(&syms);
    assert_eq!(find(&syms, "MAX").kind, SymbolKind::Macro);
    assert_eq!(find(&syms, "SQUARE").kind, SymbolKind::Macro);
    assert_eq!(find(&syms, "point").kind, SymbolKind::Struct);
    assert_eq!(find(&syms, "x").scope.as_deref(), Some("struct point"));
    assert_eq!(find(&syms, "y").kind, SymbolKind::Field);
    assert_eq!(find(&syms, "person_t").kind, SymbolKind::Type);
    assert_eq!(find(&syms, "person_t").signature, "typedef struct { … } person_t");
    assert_eq!(find(&syms, "name").kind, SymbolKind::Field);
    assert_eq!(find(&syms, "color").kind, SymbolKind::Enum);
    assert_eq!(find(&syms, "RED").kind, SymbolKind::Constant);
    assert_eq!(find(&syms, "counter").kind, SymbolKind::Variable);
    assert_eq!(find(&syms, "add").kind, SymbolKind::Function);
    let d = find(&syms, "dup_str");
    assert_eq!(d.kind, SymbolKind::Function);
    assert_eq!(d.signature, "static char *dup_str(const char *s)");
    assert_eq!(find(&syms, "main").signature, "int main(int argc, char **argv)");
    assert!(!syms.iter().any(|s| s.name == "local"));
}

#[test]
fn garbage_input_does_not_panic() {
    for lang in Lang::ALL {
        let _ = extract_symbols(lang, b"\x00\xff{{{{ fn class def ((((");
        let _ = extract_symbols(lang, b"");
    }
}
