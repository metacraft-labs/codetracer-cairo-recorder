// StarkNet contract that sends messages to L1 with
// `send_message_to_l1_syscall`.
//
// The recorder does not compile this source: it has no `fn main`, and a
// `#[starknet::contract]` entry point needs the StarkNet dispatcher
// runtime, which the in-process Sierra runner does not provide.  The
// matching test feeds `l1_messaging_test_trace.json` (the snforge-style
// trace this contract produces) through `starknet::write_starknet_trace`.
// Each `l1_message` entry carries the fields of a StarkNet message to L1
// (`from_address`, `to_address`, `payload`).
//
// `withdraw` sends one message to the L1 bridge with a three-felt payload
// (operation tag, recipient, amount); `ping` sends a one-felt payload to an
// L1 address whose leading bytes are zero, which the recorder must pad to
// the 20-byte form.
use starknet::EthAddress;

#[starknet::interface]
trait IBridge<TContractState> {
    fn withdraw(ref self: TContractState, recipient: felt252, amount: felt252);
    fn ping(ref self: TContractState);
}

#[starknet::contract]
mod Bridge {
    use starknet::{EthAddress, SyscallResultTrait};
    use starknet::syscalls::send_message_to_l1_syscall;

    const MSG_WITHDRAW: felt252 = 0;
    const L1_BRIDGE: felt252 = 0xae0ee0a63a2ce6baeeffe56e7714fb4efe48d419;
    const L1_PINGER: felt252 = 0x1234;

    #[storage]
    struct Storage {}

    #[abi(embed_v0)]
    impl BridgeImpl of super::IBridge<ContractState> {
        fn withdraw(ref self: ContractState, recipient: felt252, amount: felt252) {
            let to: EthAddress = L1_BRIDGE.try_into().unwrap();
            let payload = array![MSG_WITHDRAW, recipient, amount];
            send_message_to_l1_syscall(to.into(), payload.span()).unwrap_syscall();
        }

        fn ping(ref self: ContractState) {
            let to: EthAddress = L1_PINGER.try_into().unwrap();
            send_message_to_l1_syscall(to.into(), array![42].span()).unwrap_syscall();
        }
    }
}
