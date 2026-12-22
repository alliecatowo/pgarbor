# Amendment: explicit NO KEY UPDATE writes

An ordinary TxnKv overwrite acquires FOR UPDATE. The executor explicitly uses
`ExecTxn::put_no_key_update` for a heap update whose current lock choice is
FOR NO KEY UPDATE; the adapter preserves that mode only for this write.
An earlier weak lock does not authorize a later key-changing write.
