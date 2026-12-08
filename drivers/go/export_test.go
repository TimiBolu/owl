package owl

// Address is the server address a client was made for. Tests only.
func Address(c *Client) string { return c.Address() }
