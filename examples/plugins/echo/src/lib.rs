wit_bindgen::generate!({
    path: "../../../specification/contracts/tenon-plugin.wit",
    world: "extension",
});

use tenon::plugin::types::{Failure, FailureCode, Request, Response};

struct Echo;

impl exports::tenon::plugin::guest::Guest for Echo {
    fn run(input: Request) -> Result<Response, Failure> {
        match input.operation.as_str() {
            "echo" => Ok(Response { output_json: input.input_json }),
            _ => Err(Failure { code: FailureCode::InvalidInput, message: "unknown operation".into() }),
        }
    }
}

export!(Echo);
