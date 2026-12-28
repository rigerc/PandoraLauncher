use super::*;

use bytes::BufMut;

pub fn write_named(nbt: &NBT) -> Vec<u8> {
    let mut vec = Vec::new();
    write_named_into(nbt, &mut vec);
    vec
}

pub fn write_named_into(nbt: &NBT, vec: &mut Vec<u8>) {
    write_node(vec, &nbt.nodes, Some(&nbt.root_name), &nbt.nodes[nbt.root_index]);
}

pub fn write_protocol(nbt: &NBT) -> Vec<u8> {
    let mut vec = Vec::new();
    write_protocol_into(nbt, &mut vec);
    vec
}

pub fn write_protocol_into(nbt: &NBT, vec: &mut Vec<u8>) {
    vec.push(TAG_COMPOUND_ID.0);
    write_node(vec, &nbt.nodes, None, &nbt.nodes[nbt.root_index]);
}

fn write_node(vec: &mut Vec<u8>, nodes: &Slab<NBTNode>, name: Option<&str>, node: &NBTNode) {
    match node {
        NBTNode::Byte(value) => {
            if let Some(name) = name {
                vec.push(TAG_BYTE_ID.0);
                write_string(vec, name);
            }
            vec.put_i8(*value);
        },
        NBTNode::Short(value) => {
            if let Some(name) = name {
                vec.push(TAG_SHORT_ID.0);
                write_string(vec, name);
            }
            vec.put_i16(*value);
        },
        NBTNode::Int(value) => {
            if let Some(name) = name {
                vec.push(TAG_INT_ID.0);
                write_string(vec, name);
            }
            vec.put_i32(*value);
        },
        NBTNode::Long(value) => {
            if let Some(name) = name {
                vec.push(TAG_LONG_ID.0);
                write_string(vec, name);
            }
            vec.put_i64(*value);
        },
        NBTNode::Float(value) => {
            if let Some(name) = name {
                vec.push(TAG_FLOAT_ID.0);
                write_string(vec, name);
            }
            vec.put_f32(*value);
        },
        NBTNode::Double(value) => {
            if let Some(name) = name {
                vec.push(TAG_DOUBLE_ID.0);
                write_string(vec, name);
            }
            vec.put_f64(*value);
        },
        NBTNode::ByteArray(values) => {
            if let Some(name) = name {
                vec.push(TAG_BYTE_ARRAY_ID.0);
                write_string(vec, name);
            }
            vec.put_i32(values.len() as _);
            vec.extend_from_slice(unsafe { std::mem::transmute(values.as_slice()) });
        },
        NBTNode::String(value) => {
            if let Some(name) = name {
                vec.push(TAG_STRING_ID.0);
                write_string(vec, name);
            }
            write_string(vec, value);
        },
        NBTNode::List { type_id, children } => {
            if let Some(name) = name {
                vec.push(TAG_LIST_ID.0);
                write_string(vec, name);
            }
            vec.push(type_id.0);
            vec.put_i32(children.len() as _);
            for child in children {
                let child = &nodes[*child];
                write_node(vec, nodes, None, child);
            }
        },
        NBTNode::Compound(value) => {
            if let Some(name) = name {
                vec.push(TAG_COMPOUND_ID.0);
                write_string(vec, name);
            }
            write_compound(vec, nodes, value);
        },
        NBTNode::IntArray(values) => {
            if let Some(name) = name {
                vec.push(TAG_INT_ARRAY_ID.0);
                write_string(vec, name);
            }
            vec.put_i32(values.len() as _);
            for value in values {
                vec.put_i32(*value);
            }
        },
        NBTNode::LongArray(values) => {
            if let Some(name) = name {
                vec.push(TAG_LONG_ARRAY_ID.0);
                write_string(vec, name);
            }
            vec.put_i32(values.len() as _);
            for value in values {
                vec.put_i64(*value);
            }
        },
    }
}

fn write_compound(vec: &mut Vec<u8>, nodes: &Slab<NBTNode>, children: &NBTCompound) {
    for (child_name, child_idx) in &children.0 {
        let child = &nodes[*child_idx];
        write_node(vec, nodes, Some(child_name), child);
    }

    vec.push(TAG_END_ID.0);
}

fn write_string(vec: &mut Vec<u8>, value: &str) {
    // Java's DataInput.readUTF expects modified UTF-8, which differs from UTF-8 for
    // null characters and characters outside of the BMP (e.g. emojis)
    let bytes = cesu8::to_java_cesu8(value);
    let length = u16::try_from(bytes.len()).expect("nbt string must be at most 65535 bytes");
    vec.put_u16(length);
    vec.extend_from_slice(&bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_level_name(name: &str) -> Vec<u8> {
        let mut nbt = NBT::new();
        nbt.as_compound_mut().unwrap().insert_string("LevelName", name.to_string());
        write_named(&nbt)
    }

    fn expected_level_name(encoded_name: &[u8]) -> Vec<u8> {
        let mut expected = vec![10, 0, 0, 8, 0, 9];
        expected.extend_from_slice(b"LevelName");
        expected.extend_from_slice(&(encoded_name.len() as u16).to_be_bytes());
        expected.extend_from_slice(encoded_name);
        expected.push(0);
        expected
    }

    // The decoder also accepts regular UTF-8, so a round trip isn't enough to check the encoding
    #[test]
    fn test_strings_are_modified_utf8() {
        assert_eq!(encode_level_name("New World"), expected_level_name(b"New World"));
        assert_eq!(encode_level_name("é世"), expected_level_name("é世".as_bytes()));
        assert_eq!(encode_level_name("\u{1F600}"), expected_level_name(&[0xED, 0xA0, 0xBD, 0xED, 0xB8, 0x80]));
        assert_eq!(encode_level_name("a\0b"), expected_level_name(&[b'a', 0xC0, 0x80, b'b']));
    }

    #[test]
    fn test_round_trip() {
        let mut nbt = NBT::new_named("root \u{1F30D}".to_string());
        let mut root = nbt.as_compound_mut().unwrap();
        root.insert_byte("byte", -1);
        root.insert_short("short", i16::MIN);
        root.insert_int("int", i32::MIN);
        root.insert_long("long", i64::MIN);
        root.insert_float("float", 1.5);
        root.insert_double("double", -2.5);
        root.insert_byte_array("byte_array", vec![-1, 0, 1]);
        root.insert_int_array("int_array", vec![i32::MIN, 0, i32::MAX]);
        root.insert_long_array("long_array", vec![i64::MIN, 0, i64::MAX]);
        root.insert_string("string", "a\0\u{1F600}é世".to_string());
        root.create_list("empty_list", TAG_COMPOUND_ID);
        root.create_list("list", TAG_COMPOUND_ID).create_compound().insert_int("x", 1);
        root.create_compound("\u{1F600}").insert_string("nested", "value".to_string());

        let encoded = write_named(&nbt);
        let mut remaining = encoded.as_slice();
        let decoded = decode::read_named(&mut remaining).unwrap();

        assert!(remaining.is_empty());
        assert_eq!(decoded.root_name, nbt.root_name);
        assert_eq!(decoded, nbt);
        assert_eq!(write_named(&decoded), encoded);
    }
}
