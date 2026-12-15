pub mod hints;
pub mod req;
pub mod resp;
pub mod stream;

pub use req::{
    format_tool_result_content, response_format_from_output_config, strip_anthropic_sidecar,
    translate_anthropic_request, EMPTY_USER_TURN_CONTENT,
};
pub use resp::translate_openai_response_to_anthropic;
pub use stream::AnthropicStreamTranslator;
