//! Compact declarations shared by package providers with literal prefixes.

macro_rules! argument_commands {
    ($( $($name:literal)|+ => ($shape:literal, $data:literal) ),+ $(,)?) => {
        crate::packages::command_specs! {
            fixed_command_spec, BTreeMap<String, CommandRule>, Signature;
            $( $($name)|+ => ($shape, $data), )+
        }

        pub(super) fn specification(name: &str) -> Option<(&'static str, &'static str)> {
            fixed_command_spec(name).map(|spec| (spec.signature, spec.data_prefix))
        }
    };
}

pub(crate) use argument_commands;
