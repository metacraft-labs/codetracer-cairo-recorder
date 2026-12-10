// StarkNet contract pin for the storage_read / storage_write event
// shape exercised by the M4 SnforgeTrace path.
//
// The recorder does not compile this source through the Sierra/CASM
// pipeline (it has no `fn main` and the `#[starknet::contract]` attribute
// requires the dispatcher plumbing).  Instead the matching test pipes
// the canonical `storage_test_trace.json` snforge fixture through
// `starknet::write_starknet_trace`, which converts the storage
// read/write entries into the same event shape that real snforge runs
// produce.  The Cairo source lives alongside the JSON to document the
// contract that produced the trace.
//
// `deposit` adds to the caller's entry of the `balances` map.  A map
// entry's storage slot is `pedersen(sn_keccak("balances"), caller)`; the
// trace carries the slot and the map key, and the recorder records both.
#[starknet::interface]
trait ICounter<TContractState> {
    fn increment(ref self: TContractState, by: felt252);
    fn get(self: @TContractState) -> felt252;
    fn deposit(ref self: TContractState, amount: u128);
}

#[starknet::contract]
mod Counter {
    use starknet::{ContractAddress, get_caller_address};
    use starknet::storage::{
        Map, StoragePathEntry, StoragePointerReadAccess, StoragePointerWriteAccess,
    };

    #[storage]
    struct Storage {
        value: felt252,
        balances: Map<ContractAddress, u128>,
    }

    #[abi(embed_v0)]
    impl CounterImpl of super::ICounter<ContractState> {
        fn increment(ref self: ContractState, by: felt252) {
            let current = self.value.read();
            self.value.write(current + by);
        }

        fn get(self: @ContractState) -> felt252 {
            self.value.read()
        }

        fn deposit(ref self: ContractState, amount: u128) {
            let caller = get_caller_address();
            let current = self.balances.entry(caller).read();
            self.balances.entry(caller).write(current + amount);
        }
    }
}
