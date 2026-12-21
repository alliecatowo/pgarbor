use std::io::BufRead;
fn main() {
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let bytes: Vec<u8> = (0..line.len()/2).map(|i| u8::from_str_radix(&line[2*i..2*i+2], 16).unwrap()).collect();
        let s = String::from_utf8(bytes).unwrap();
        match pgarbor_types::tslex::parse(&s) {
            Ok(t) => println!("{}", t.iter().map(|t| format!("{}:{}", t.kind, t.text.bytes().map(|b| format!("{b:02x}")).collect::<String>())).collect::<Vec<_>>().join(",")),
            Err(e) => println!("ERR {}", e.message),
        }
    }
}
