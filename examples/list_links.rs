//! Prints every network link found by `links::enumerate()`.

fn main() {
    match wirefork::links::enumerate(&Default::default()) {
        Ok(links) => {
            for l in links {
                println!("{l:#?}");
            }
        }
        Err(e) => eprintln!("enumerate failed: {e}"),
    }
}
