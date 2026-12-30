use starlark::{
	environment::Module,
	eval::Evaluator,
	values::{
		AllocValue, //
		OwnedFrozenValue,
	},
};

use crate::{
	starlark_context::StarContext, //
	starlark_object_library::StarGeneratorVars,
};

pub(crate) fn eval_vars(func: &OwnedFrozenValue, ctx: StarContext, name: &str) -> Result<StarGeneratorVars, String> {
	Module::with_temp_heap(|module| {
		let mut evaluator = Evaluator::new(&module);
		let ctx_val = ctx.alloc_value(evaluator.heap());
		let func_val = evaluator.heap().access_owned_frozen_value(func);
		let result_val = match evaluator.eval_function(func_val, &[ctx_val], &[]) {
			Ok(x) => x,
			Err(e) => return Err(format!("Could not evaluate generator function used in {}: {}", name, e)),
		};
		StarGeneratorVars::from_value(result_val)
			.cloned()
			.ok_or_else(|| format!("Result of generator function could not be unpacked: {}", name))
	})
}
