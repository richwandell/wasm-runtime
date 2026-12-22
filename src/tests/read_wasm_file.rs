#[cfg(feature = "print_in_tests")]
use crate::read_wasm_file;
#[cfg(feature = "print_in_tests")]
use crate::sections::read_sections;

#[test]
#[cfg(feature = "print_in_tests")]
fn read_wasm_file() {
    read_wasm_file!(cursor, "wasm/code-br-table.wasm");

    let sections = read_sections(&mut cursor).unwrap();
    println!("{:#?}", sections);
}
