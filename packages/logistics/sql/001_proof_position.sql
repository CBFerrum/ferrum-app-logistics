-- 001_proof_position.sql: where a driver's phone was at each proof is the driver's personal data, and the platform's
-- erasure cannot take a decimal field. A driver erased (the platform empties the address the record is matched by) takes
-- the positions of their proofs with them, in the same transaction, whoever empties the address. A proof is a trip's, and
-- a trip names its driver: the proof's own outcome, time and signature stay as they were recorded.
create function logistics_driver_erased() returns trigger language plpgsql as $$
begin
  update e_proof_of_delivery p set latitude = null, longitude = null
    from e_trip t
   where t.tenant_id = p.tenant_id and t.id = p.trip
     and p.tenant_id = new.tenant_id and t.driver = new.id
     and (p.latitude is not null or p.longitude is not null);
  return new;
end $$;

create trigger logistics_driver_erased after update of email on e_driver
  for each row when (coalesce(old.email, '') <> '' and coalesce(new.email, '') = '') execute function logistics_driver_erased();
